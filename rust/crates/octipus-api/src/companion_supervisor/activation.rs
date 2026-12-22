//! `activation.ts`: a maintenance session's restart of Octipus itself.
//!
//! `activate` only records a durable receipt (`queued`). [`tick`] launches
//! it once the operator's capability, the session's authority and the
//! acceptance evidence for the exact source all still hold and (by default)
//! no work is running; the restart is handed to a fixed, detached launcher
//! that outlives this process and reports through an atomic receipt file.
//! An outcome nobody saw is `unknown` and is inspected, never replayed.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use octipus_tools::ToolContext;
use octipus_tools::companion::{MaintenanceProfile, maintenance_profile};
use octipus_tools::middleware::Caller;
use octipus_tools::paths::is_inside;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::Error;
use super::maintenance::{Host, directory, owned_runs};
use super::maintenance_evidence::{assert_acceptance, check_launcher, launcher_file};
use crate::AppState;

/// A launched receipt with no answer this long becomes `unknown`.
const LAUNCH_GRACE_SECS: f64 = 600.0;
const LIVE_GOAL: [&str; 3] = ["paused", "completed", "cancelled"];

/// The receipt as the owner and the model read it (Node's row).
const ROW: &str = "jsonb_build_object('id', id, 'goalId', goal_id, 'sessionId', session_id,
    'requestKey', request_key, 'authorityRevision', authority_revision, 'binding', binding,
    'root', root, 'status', status, 'resumeIds', resume_ids, 'resumeGenerations', resume_generations,
    'result', result, 'createdAt', created_at, 'updatedAt', updated_at)::text";

/// The fixed launcher: restarts the installation at `$2` and writes the
/// receipt `$1` atomically. Nothing model-authored reaches it but the
/// receipt's id (`$3`, a UUID) and the approved root.
const LAUNCHER: &str = r#"file=$1; root=$2; id=$3
cd "$root" || exit 1
if OCTI_NO_BROWSER=1 timeout 300 ./bin/octi restart web </dev/null >/dev/null 2>&1; then
  status=restarted; result='External launcher completed restart. Verify the running version and affected runtime before resolving the incident.'
else
  status=failed; result='External launcher failed or timed out. Inspect service state; do not repeat activation blindly.'
fi
printf '{"id":"%s","status":"%s","result":"%s"}' "$id" "$status" "$result" > "$file.tmp" && mv "$file.tmp" "$file""#;

/// `receiptFile(id)`: under `OCTIPUS_STATE_DIR`, else `~/.octipus`.
fn receipt_file(id: &str) -> PathBuf {
    receipt_dir().join(format!("{id}.json"))
}

fn receipt_dir() -> PathBuf {
    let base = std::env::var_os("OCTIPUS_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".octipus")))
        .unwrap_or_else(|| PathBuf::from(".octipus"));
    base.join("companion-activation")
}

/// Whether any of `roots` contains (or lies inside) the receipts' directory:
/// a maintenance command could then write a receipt the launcher never did.
pub(crate) fn overlaps_state_dir<'a>(roots: impl IntoIterator<Item = &'a str>) -> bool {
    let dir = receipt_dir();
    // The directory may not exist yet: resolve its nearest existing ancestor.
    let mut head = dir.as_path();
    let real = loop {
        if let Ok(r) = std::fs::canonicalize(head) {
            break r.join(dir.strip_prefix(head).unwrap_or(Path::new("")));
        }
        match head.parent() {
            Some(p) => head = p,
            None => break dir.clone(),
        }
    };
    let real = real.to_string_lossy().into_owned();
    roots
        .into_iter()
        .any(|r| is_inside(r, &real) || is_inside(&real, r))
}

/// A receipt file the launcher could have written: a plain file of this
/// process's user that nobody else can write.
fn trusted_receipt(file: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(file).is_ok_and(|m| {
        m.is_file() && m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o022 == 0
    })
}

async fn revision(db: &PgPool, user: &str, workspace: &str) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT revision FROM companion_settings WHERE user_id = $1::uuid AND workspace_id = $2::uuid",
    )
    .bind(user)
    .bind(workspace)
    .fetch_optional(db)
    .await
}

/// `queueCompanionActivation`: record the intent. The receipt of a retried
/// `requestKey` is returned as it is.
///
/// # Errors
/// Node's refusals.
pub(crate) async fn queue(
    state: &AppState,
    ctx: &ToolContext,
    request_key: &str,
    root: &str,
) -> Result<Value, octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    // Refusals are before anything is recorded: a definite no-op.
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let db = state.db().map_err(|e| fail(&e.to_string()))?;
    let host = Host::read(state)
        .await
        .ok_or_else(|| fail("Maintenance authority is unavailable"))?;
    let runtime = host.runtime(&ctx.user_id).map_err(|e| fail(&e))?;
    let delegation = maintenance_profile(db, &host.caller(ctx)).await;
    let root = directory(&runtime, root).map_err(|e| fail(&e))?;
    let Some(delegation) = delegation
        .filter(|_| runtime.allow_activation && Path::new(&root).join("bin/octi").is_file())
    else {
        return Err(fail(
            "Activation requires an approved installation directory and activation capability",
        ));
    };
    assert_acceptance(db, &ctx.session_id, &root, &runtime.binding)
        .await
        .map_err(|e| fail(&e))?;
    let workspace = ctx.workspace_id.as_deref().unwrap_or_default();
    let existing = receipt(db, &delegation.goal_id, request_key)
        .await
        .map_err(|e| fail(&e.to_string()))?;
    if let Some(found) = existing {
        return Ok(found);
    }
    let rev = revision(db, &ctx.user_id, workspace)
        .await
        .map_err(|e| fail(&e.to_string()))?
        .ok_or_else(|| fail("Companion authority is unavailable"))?;
    let inserted: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH r AS (INSERT INTO companion_activations (goal_id, session_id, request_key, authority_revision, binding, root)
           VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6) ON CONFLICT DO NOTHING RETURNING *)
         SELECT {ROW} FROM r"
    )))
    .bind(&delegation.goal_id)
    .bind(&ctx.session_id)
    .bind(request_key)
    .bind(rev)
    .bind(&runtime.binding)
    .bind(&root)
    .fetch_optional(db)
    .await
    .map_err(|e| fail(&e.to_string()))?;
    if let Some(text) = inserted {
        return serde_json::from_str(&text).map_err(|e| fail(&e.to_string()));
    }
    receipt(db, &delegation.goal_id, request_key)
        .await
        .map_err(|e| fail(&e.to_string()))?
        .ok_or_else(|| fail("Another activation is pending; inspect its receipt"))
}

async fn receipt(db: &PgPool, goal: &str, key: &str) -> Result<Option<Value>, sqlx::Error> {
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW} FROM companion_activations WHERE goal_id = $1::uuid AND request_key = $2::uuid"
    )))
    .bind(goal)
    .bind(key)
    .fetch_optional(db)
    .await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

/// `reconcileCompanionActivation`: an `unknown` receipt is freed only by a
/// passing `activation` check of this session recorded after it went
/// unknown, with no failing check of the same receipt at or after it.
///
/// # Errors
/// Node's refusals.
pub(crate) async fn reconcile(
    state: &AppState,
    ctx: &ToolContext,
    activation: &str,
    evidence: &str,
) -> Result<Value, octipus_tools::ToolError> {
    use octipus_tools::ToolError;
    // Refusals are before anything is recorded: a definite no-op.
    let fail = |m: &str| ToolError::NotExecuted(m.to_owned());
    let db = state.db().map_err(|e| fail(&e.to_string()))?;
    let host = Host::read(state)
        .await
        .ok_or_else(|| fail("Maintenance authority is unavailable"))?;
    let Some(scope) = maintenance_profile(db, &host.caller(ctx)).await else {
        return Err(fail("Current maintenance authority is required"));
    };
    let sql = |e: sqlx::Error| ToolError::Failed(e.to_string());
    let refused = "Inspect current service state with a fresh activation check before reconciling this unknown receipt";
    let receipt: Option<(String, i64)> = sqlx::query_as(
        "SELECT status, (extract(epoch FROM updated_at) * 1000000)::bigint FROM companion_activations
          WHERE id = $1::uuid AND goal_id = $2::uuid",
    )
    .bind(activation)
    .bind(&scope.goal_id)
    .fetch_optional(db)
    .await
    .map_err(sql)?;
    let found: Option<(bool, Option<String>, i64)> = sqlx::query_as(
        "SELECT passed, detail->>'checkScope', (extract(epoch FROM created_at) * 1000000)::bigint
           FROM verification_evidence WHERE id = $1::uuid AND session_id = $2::uuid",
    )
    .bind(evidence)
    .bind(&ctx.session_id)
    .fetch_optional(db)
    .await
    .map_err(sql)?;
    let scope_name = format!("activation:{activation}");
    let (Some((status, updated)), Some((true, Some(kind), at))) = (receipt, found) else {
        return Err(fail(refused));
    };
    if status != "unknown" || at <= updated || kind != scope_name {
        return Err(fail(refused));
    }
    let later: Option<String> = sqlx::query_scalar(
        "SELECT id::text FROM verification_evidence
          WHERE session_id = $1::uuid AND NOT passed AND detail->>'checkScope' = $2
            AND (extract(epoch FROM created_at) * 1000000)::bigint >= $3 LIMIT 1",
    )
    .bind(&ctx.session_id)
    .bind(&scope_name)
    .bind(at)
    .fetch_optional(db)
    .await
    .map_err(sql)?;
    if later.is_some() {
        return Err(fail(
            "A later failing check supersedes this activation pass",
        ));
    }
    let updated: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH r AS (UPDATE companion_activations
           SET status = 'reconciled', result = $3, updated_at = now()
         WHERE id = $1::uuid AND goal_id = $2::uuid AND status = 'unknown' RETURNING *)
         SELECT {ROW} FROM r"
    )))
    .bind(activation)
    .bind(&scope.goal_id)
    .bind(format!(
        "Current service inspected by {evidence}; no restart replayed."
    ))
    .fetch_optional(db)
    .await
    .map_err(sql)?;
    updated
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| fail(refused))
}

/// One pending receipt of the sweep.
struct Pending {
    id: String,
    session: String,
    revision: i32,
    binding: String,
    root: String,
    status: String,
    age_secs: f64,
    goal: String,
    user: String,
    workspace: String,
    goal_state: String,
}

/// `tickCompanionActivation`: the one queued or launched receipt.
///
/// # Errors
/// A failed query; the next tick retries.
#[allow(clippy::type_complexity)] // one row of one query
pub(crate) async fn tick(state: &Arc<AppState>) -> Result<(), Error> {
    let Ok(db) = state.db() else {
        return Ok(());
    };
    let found: Option<(
        String,
        String,
        i32,
        String,
        String,
        String,
        f64,
        String,
        String,
        String,
        String,
    )> = sqlx::query_as(
        "SELECT r.id::text, r.session_id::text, r.authority_revision, r.binding, r.root, r.status,
                    extract(epoch FROM now() - r.updated_at)::float8,
                    g.id::text, g.user_id::text, g.workspace_id::text, g.state
               FROM companion_activations r JOIN companion_goals g ON g.id = r.goal_id
              WHERE r.status IN ('queued','launched') LIMIT 1",
    )
    .fetch_optional(db)
    .await?;
    let Some(f) = found else {
        return Ok(());
    };
    let p = Pending {
        id: f.0,
        session: f.1,
        revision: f.2,
        binding: f.3,
        root: f.4,
        status: f.5,
        age_secs: f.6,
        goal: f.7,
        user: f.8,
        workspace: f.9,
        goal_state: f.10,
    };
    let host = Host::read(state).await;
    let authority = match &host {
        Some(h) => authority(db, h, &p).await?,
        None => None,
    };
    let authorized = authority.is_some_and(|a| a.goal_id == p.goal)
        && revision(db, &p.user, &p.workspace).await? == Some(p.revision);
    if p.status == "launched" {
        return settle(db, &p).await;
    }
    launch(db, host.as_ref(), &p, authorized).await
}

async fn authority(
    db: &PgPool,
    host: &Host,
    p: &Pending,
) -> Result<Option<MaintenanceProfile>, sqlx::Error> {
    let caller = Caller {
        user_id: p.user.clone(),
        session_id: p.session.clone(),
        workspace_id: Some(p.workspace.clone()),
        trigger: "monitor".into(),
        companion_maintenance: host.config.clone(),
        ..Caller::default()
    };
    Ok(maintenance_profile(db, &caller).await)
}

/// A launched receipt: its file says how the launcher ended, or, long
/// enough without one, that nobody knows.
async fn settle(db: &PgPool, p: &Pending) -> Result<(), Error> {
    let file = receipt_file(&p.id);
    let text = trusted_receipt(&file)
        .then(|| std::fs::read_to_string(&file).ok())
        .flatten();
    let reported: Option<Value> = text.and_then(|t| serde_json::from_str(&t).ok());
    let status = reported
        .as_ref()
        .filter(|r| r["id"] == p.id.as_str())
        .and_then(|r| r["status"].as_str())
        .filter(|s| ["restarted", "failed"].contains(s));
    let (Some(status), Some(result)) =
        (status, reported.as_ref().and_then(|r| r["result"].as_str()))
    else {
        if p.age_secs > LAUNCH_GRACE_SECS {
            sqlx::query(
                "UPDATE companion_activations SET status = 'unknown', updated_at = now(),
                   result = 'Activation receipt interrupted; inspect service state before any retry.'
                 WHERE id = $1::uuid AND status = 'launched'",
            )
            .bind(&p.id)
            .execute(db)
            .await?;
        }
        return Ok(());
    };
    let mut tx = db.begin().await?;
    let closed: Option<String> = sqlx::query_scalar(
        "UPDATE companion_activations SET status = $2, result = left($3, 2000), updated_at = now()
          WHERE id = $1::uuid AND status = 'launched' RETURNING id::text",
    )
    .bind(&p.id)
    .bind(status)
    .bind(result)
    .fetch_optional(&mut *tx)
    .await?;
    if closed.is_none() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO companion_events (goal_id, session_id, kind, source_id, state)
         VALUES ($1::uuid, $2::uuid, 'activation', $3, $4)",
    )
    .bind(&p.goal)
    .bind(&p.session)
    .bind(&p.id)
    .bind(if status == "restarted" {
        "completed"
    } else {
        "failed"
    })
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // ponytail: Node queues a `resume_pipeline` action per captured paused
    // run here (only while authorized). The Rust dispatcher cannot run that
    // kind, and a queued one would hold back every later action of its
    // session, so none is queued; the captured ids stay on the receipt
    // (`resume_ids`). Add with the native pipeline resume.
    Ok(())
}

/// A queued receipt: revoked or stale ones fail, a still-valid one waits for
/// quiet (by default) and is then claimed, written and handed to the launcher.
#[allow(clippy::too_many_lines)] // Node's steps, in Node's order
async fn launch(
    db: &PgPool,
    host: Option<&Host>,
    p: &Pending,
    authorized: bool,
) -> Result<(), Error> {
    let fail = |text: &'static str| {
        sqlx::query(
            "UPDATE companion_activations SET status = 'failed', result = $2, updated_at = now()
              WHERE id = $1::uuid AND status = 'queued'",
        )
        .bind(&p.id)
        .bind(text)
        .execute(db)
    };
    let Some(runtime) = host.and_then(|h| h.runtime(&p.user).ok()) else {
        fail("Maintenance runtime authority is unavailable or revoked.").await?;
        return Ok(());
    };
    let session_active: Option<bool> =
        sqlx::query_scalar("SELECT status::text = 'active' FROM sessions WHERE id = $1::uuid")
            .bind(&p.session)
            .fetch_optional(db)
            .await?;
    if !authorized
        || runtime.binding != p.binding
        || !runtime.allow_activation
        || session_active != Some(true)
        || LIVE_GOAL.contains(&p.goal_state.as_str())
    {
        fail("Activation authorization was revoked or paused.").await?;
        return Ok(());
    }
    let Ok(accepted) = assert_acceptance(db, &p.session, &p.root, &runtime.binding).await else {
        fail("Source or acceptance evidence changed before activation.").await?;
        return Ok(());
    };
    // The launcher runs `bin/octi`: it must be the verified file, not a swapped one.
    let (root, bound) = (p.root.clone(), accepted);
    let launcher = tokio::task::spawn_blocking(move || check_launcher(&root, &bound)).await;
    if !matches!(launcher, Ok(Ok(()))) {
        fail("The activation launcher is not part of the verified source.").await?;
        return Ok(());
    }
    let waits = host.is_some_and(Host::waits);
    let (busy, runs): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM agents WHERE status = 'running'),
                EXISTS (SELECT 1 FROM pipelines WHERE status IN ('running','awaiting_approval'))",
    )
    .fetch_one(db)
    .await?;
    if waits && (busy || runs) {
        return Ok(());
    }
    let owned = owned_runs(db, &p.goal, &p.user, &p.workspace).await?;
    let mut tx = db.begin().await?;
    sqlx::query("SELECT id FROM companion_admission_mutex WHERE id = 'activation' FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let settings: Option<(bool, String, i32)> = sqlx::query_as(
        "SELECT enabled, autonomy, revision FROM companion_settings
          WHERE user_id = $1::uuid AND workspace_id = $2::uuid FOR SHARE",
    )
    .bind(&p.user)
    .bind(&p.workspace)
    .fetch_optional(&mut *tx)
    .await?;
    let goal: Option<String> =
        sqlx::query_scalar("SELECT state FROM companion_goals WHERE id = $1::uuid FOR SHARE")
            .bind(&p.goal)
            .fetch_optional(&mut *tx)
            .await?;
    let repair = matches!(&settings, Some((true, a, r)) if a == "repair" && *r == p.revision);
    if !repair || goal.as_deref().is_none_or(|s| LIVE_GOAL.contains(&s)) {
        return Ok(());
    }
    if waits {
        let (worker, run, action, wake): (bool, bool, bool, bool) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM agents WHERE status = 'running'),
                    EXISTS (SELECT 1 FROM pipelines WHERE status IN ('running','awaiting_approval')),
                    EXISTS (SELECT 1 FROM companion_actions WHERE status = 'running'),
                    EXISTS (SELECT 1 FROM companion_wakes WHERE status = 'running')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if worker || run || action || wake {
            return Ok(());
        }
    }
    let ids: Vec<&str> = owned.iter().map(|(id, _)| id.as_str()).collect();
    let generations: serde_json::Map<String, Value> =
        owned.iter().map(|(id, g)| (id.clone(), json!(g))).collect();
    let claimed: Option<String> = sqlx::query_scalar(
        "UPDATE companion_activations SET status = 'launched', resume_ids = $2::jsonb,
           resume_generations = $3::jsonb, updated_at = now()
          WHERE id = $1::uuid AND status = 'queued' RETURNING id::text",
    )
    .bind(&p.id)
    .bind(json!(ids).to_string())
    .bind(Value::Object(generations).to_string())
    .fetch_optional(&mut *tx)
    .await?;
    if claimed.is_none() {
        return Ok(());
    }
    tx.commit().await?;
    // Durable intent first; a crash between the commit and the file leaves a
    // `launched` receipt that goes `unknown`, never a second restart.
    if let Err(err) = hand_off(&p.id, &p.root) {
        tracing::error!(%err, activation = %p.id, "External activation launcher could not start");
        sqlx::query(
            "UPDATE companion_activations SET status = 'failed', result = 'External launcher could not start.',
               updated_at = now() WHERE id = $1::uuid AND status = 'launched'",
        )
        .bind(&p.id)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Write the receipt's intent (owner-only), then start the fixed launcher in
/// its own process group with no inherited stdio, so it survives this
/// process being restarted.
fn hand_off(id: &str, root: &str) -> std::io::Result<()> {
    launcher_file(root).map_err(std::io::Error::other)?;
    let file = receipt_file(id);
    if let Some(dir) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&file)?
        .write_all(
            json!({ "id": id, "root": root, "status": "launched" })
                .to_string()
                .as_bytes(),
        )?;
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(LAUNCHER)
        .arg("sh")
        .arg(&file)
        .arg(root)
        .arg(id)
        .current_dir(root)
        .env("OCTI_NO_BROWSER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    // Reaped only while this process lives; the launcher itself does not depend on it.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_plain_receipt_of_this_user_is_believed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.json");
        std::fs::write(&file, "{}").unwrap();
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o644)).unwrap();
        assert!(trusted_receipt(&file));
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o666)).unwrap();
        assert!(!trusted_receipt(&file));
        let link = dir.path().join("l.json");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(!trusted_receipt(&link));
        assert!(!trusted_receipt(&dir.path().join("none")));
    }

    #[test]
    fn launcher_reports_through_an_atomic_receipt_and_never_a_model_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let octi = root.join("bin/octi");
        std::fs::write(&octi, "#!/bin/sh\n[ \"$1 $2\" = \"restart web\" ]\n").unwrap();
        std::fs::set_permissions(&octi, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let file = dir.path().join("r.json");
        std::fs::write(&file, "{}").unwrap();
        let id = "11111111-1111-4111-8111-111111111111";
        let ran = Command::new("/bin/sh")
            .args(["-c", LAUNCHER, "sh"])
            .arg(&file)
            .arg(&root)
            .arg(id)
            .status()
            .unwrap();
        assert!(ran.success());
        let out: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            (out["id"].as_str(), out["status"].as_str()),
            (Some(id), Some("restarted"))
        );
        // A failing restart is reported as failed, not retried.
        std::fs::write(&octi, "#!/bin/sh\nexit 3\n").unwrap();
        Command::new("/bin/sh")
            .args(["-c", LAUNCHER, "sh"])
            .arg(&file)
            .arg(&root)
            .arg(id)
            .status()
            .unwrap();
        let out: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(out["status"], "failed");
    }
}
