//! The action-recovery journal of a mutating tool call (`ActionRecovery.run`
//! in src/core/action-recovery.ts, over `ToolActionRepository` and
//! `acknowledgeRecoveryApproval`): before a mutation, earlier calls of the
//! session whose outcome is unknown must be reviewed; each mutation leaves a
//! `tool_actions` row whose status says how it ended.
//!
//! An attended caller is asked through [`crate::approval`] (a pipeline caller
//! is refused, see [`crate::approval::promptable`]). Not here: pipeline
//! replay review (`reviewPipeline`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::middleware::{Caller, DispatchError, Route, audit, route_approval};
use crate::permissions::Level;

/// The tool groups that share one workspace lock and conflict with each other.
const WORKSPACE_TOOLS: &[&str] = &["shell", "filesystem", "git", "docker", "terminal"];

/// Ids of the calls this process is running (`ActionRecovery.active`).
static ACTIVE: Mutex<Option<HashSet<String>>> = Mutex::new(None);
/// One lock per (user, session, resource) (`ActionRecovery.locks`).
// ponytail: entries are never removed; one small mutex per session and
// resource. Drop idle ones if a long-lived process ever holds millions.
#[allow(clippy::type_complexity)]
static LOCKS: Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);

fn active<T>(f: impl FnOnce(&mut HashSet<String>) -> T) -> T {
    f(ACTIVE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashSet::new))
}

/// `ActionRecovery.isActive`: the call `id` is still executing here.
#[must_use]
pub fn is_active(id: &str) -> bool {
    active(|set| set.contains(id))
}

fn lock_for(key: String) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(
        locks
            .get_or_insert_with(HashMap::new)
            .entry(key)
            .or_default(),
    )
}

/// `isReadOnlyAction`.
#[must_use]
pub fn is_read_only_action(action: &str) -> bool {
    matches!(action, "read" | "list" | "search" | "inspect")
}

/// `actionsConflict`.
fn conflict(previous: &str, next: &str) -> bool {
    previous == next
        || previous == "mcp"
        || next == "mcp"
        || (WORKSPACE_TOOLS.contains(&previous) && WORKSPACE_TOOLS.contains(&next))
}

/// `canonical`: `JSON.stringify` with object keys sorted (UTF-16 order).
pub(crate) fn canonical(v: &Value) -> String {
    match v {
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::from(k.as_str()), canonical(&o[k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => octipus_models::js::stringify(other),
    }
}

/// The `argument_hash` of a call.
#[must_use]
pub fn argument_hash(args: &Map<String, Value>) -> String {
    Sha256::digest(canonical(&Value::Object(args.clone())).as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// One unreviewed journal row.
#[derive(Debug)]
struct Pending {
    id: String,
    tool_id: String,
    tool_name: String,
    status: String,
    /// `createdAt.toISOString()`.
    created_at: String,
}

/// `describeActions`.
fn describe(rows: &[Pending]) -> String {
    let mut lines: Vec<String> = rows
        .iter()
        .take(20)
        .map(|r| {
            let outcome = match r.status.as_str() {
                "completed" => "returned previously (finished attempt, not necessarily success)",
                "started" => "outcome unknown: no durable completion was recorded; the run may have stopped or storage may have failed",
                _ => "outcome unknown: execution was interrupted or its result did not confirm what happened",
            };
            format!("- {} at {}: {outcome}; record {}", r.tool_name, r.created_at, r.id)
        })
        .collect();
    if rows.len() > 20 {
        lines.push(format!("… {} additional actions", rows.len() - 20));
    }
    lines.join("\n")
}

const ISO: &str = r#"to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')"#;

/// `ToolActionRepository.pending`.
async fn pending(db: &PgPool, user: &str, session: &str) -> Result<Vec<Pending>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id::text, tool_id, tool_name, status, {ISO} FROM tool_actions
         WHERE user_id = $1 AND session_id = $2 AND reviewed_at IS NULL AND status IN ('started', 'uncertain')"
    )))
    .bind(user)
    .bind(session)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, tool_id, tool_name, status, created_at)| Pending {
            id,
            tool_id,
            tool_name,
            status,
            created_at,
        })
        .collect())
}

fn is_uuid(s: &str) -> bool {
    crate::workspace_fs::is_real_user_id(s)
}

/// `recoveryActionIds`: the ids a recovery approval covers, from its
/// immutable snapshot (or, for old requests, its `describeActions` lines).
fn recovery_action_ids(action: &str, has_session: bool, context: &Value) -> Vec<String> {
    if !matches!(action, "retry" | "replay_pipeline") || !has_session {
        return Vec::new();
    }
    let args = context.get("toolArguments").cloned().unwrap_or(Value::Null);
    let mut out: Vec<String> = Vec::new();
    let mut push = |id: String| {
        if !out.contains(&id) {
            out.push(id);
        }
    };
    if let Some(ids) = args.get("recoveryActionIds") {
        match ids.as_array() {
            Some(a) if a.iter().all(|i| i.as_str().is_some_and(is_uuid)) => {
                a.iter()
                    .filter_map(Value::as_str)
                    .for_each(|i| push(i.to_lowercase()));
            }
            _ => {}
        }
        return out;
    }
    let key = if action == "retry" {
        "previousActions"
    } else {
        "warning"
    };
    let Some(text) = args.get(key).and_then(Value::as_str) else {
        return out;
    };
    // `/^- [^\r\n]+ at [0-9TZ:.+-]+: [^\r\n]*; record ([0-9a-f-]{36})$/gim`
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        let Some(cut) = rest
            .len()
            .checked_sub(36)
            .filter(|c| rest.is_char_boundary(*c))
        else {
            continue;
        };
        let (id, head) = (&rest[cut..], &rest[..cut]);
        let Some(head) = head.strip_suffix("; record ") else {
            continue;
        };
        let shaped = id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && head.split(" at ").skip(1).any(|t| {
                t.split_once(": ").is_some_and(|(stamp, _)| {
                    !stamp.is_empty()
                        && stamp
                            .bytes()
                            .all(|b| b.is_ascii_digit() || b"TZtz:.+-".contains(&b))
                })
            });
        let lower = id.to_lowercase();
        if shaped && is_uuid(&lower) {
            push(lower);
        }
    }
    out
}

/// Drizzle's text of the `reconcileApproved` lookup.
const APPROVED_SQL: &str = "select \"id\", \"user_id\", \"agent_id\", \"session_id\", \"workspace_id\", \"skill_id\", \"action\", \"context\", \"status\", \"resolved_by\", \"resolved_at\", \"resolution\", \"expires_at\", \"created_at\" from \"permission_requests\" where (\"permission_requests\".\"user_id\" = $1 and \"permission_requests\".\"session_id\" = $2 and \"permission_requests\".\"skill_id\" = $3 and \"permission_requests\".\"status\" = $4) order by \"permission_requests\".\"resolved_at\"";

/// `reconcileApproved`: approvals answered after their waiter went away.
async fn reconcile_approved(
    db: &PgPool,
    user: &str,
    session: &str,
    pending_ids: &[String],
) -> Result<u64, sqlx::Error> {
    if pending_ids.is_empty() {
        return Ok(0);
    }
    let mut tx = db.begin().await?;
    let requests: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id::text, action, context::text FROM permission_requests
         WHERE user_id = $1::uuid AND session_id = $2::uuid AND skill_id = 'action_recovery' AND status = 'approved'
         ORDER BY resolved_at",
    )
    .bind(user)
    .bind(session)
    .fetch_all(&mut *tx)
    .await?;
    let mut reviewed = 0;
    for (id, action, context) in requests {
        let context: Value = serde_json::from_str(&context).unwrap_or(Value::Null);
        let ids = recovery_action_ids(&action, true, &context);
        if !ids.iter().any(|i| pending_ids.contains(i)) {
            continue;
        }
        reviewed += sqlx::query(
            "UPDATE tool_actions SET reviewed_at = coalesce(date_trunc('milliseconds', r.resolved_at), now()), review_id = r.id::text
             FROM permission_requests r
             WHERE r.id = $1::uuid AND tool_actions.user_id = $2 AND tool_actions.session_id = $3
               AND tool_actions.id::text = ANY($4) AND tool_actions.reviewed_at IS NULL
               AND tool_actions.created_at <= r.created_at",
        )
        .bind(&id)
        .bind(user)
        .bind(session)
        .bind(&ids)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    tx.commit().await?;
    Ok(reviewed)
}

/// `ToolActionRepository.acknowledge`.
async fn acknowledge(
    db: &PgPool,
    user: &str,
    session: &str,
    ids: &[String],
    review_id: &str,
) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE tool_actions SET reviewed_at = now(), review_id = $4
         WHERE user_id = $1 AND session_id = $2 AND id::text = ANY($3)",
    )
    .bind(user)
    .bind(session)
    .bind(ids)
    .bind(review_id)
    .execute(db)
    .await?;
    Ok(())
}

/// `automaticRecoveryAllowed` without execution environments: the user's
/// own `preferences.autoApproveRecovery`.
async fn automatic_allowed(db: &PgPool, caller: &Caller) -> Result<bool, sqlx::Error> {
    if !is_uuid(&caller.user_id) || caller.trigger == "remote" {
        return Ok(false);
    }
    let allowed: Option<bool> = sqlx::query_scalar(
        "SELECT is_active AND kind = 'local' AND coalesce(preferences -> 'autoApproveRecovery' = 'true'::jsonb, false)
         FROM users WHERE id = $1::uuid",
    )
    .bind(&caller.user_id)
    .fetch_optional(db)
    .await?;
    Ok(allowed == Some(true))
}

fn db_failure(e: &sqlx::Error) -> DispatchError {
    DispatchError::Failed(e.to_string())
}

/// `reviewPending`: settle or refuse the session's unreviewed actions that
/// conflict with `tool_id`.
async fn review_pending(
    db: &PgPool,
    caller: &Caller,
    tool_id: &str,
    next_tool: &str,
) -> Result<(), DispatchError> {
    let (user, session) = (&caller.user_id, &caller.session_id);
    loop {
        let unresolved: Vec<Pending> = pending(db, user, session)
            .await
            .map_err(|e| db_failure(&e))?
            .into_iter()
            .filter(|r| !active(|a| a.contains(&r.id)))
            .collect();
        if !unresolved.is_empty() {
            if !is_uuid(session) {
                // Node binds the session to a uuid column and throws Drizzle's
                // error: an API call (session '') with unreviewed actions
                // never runs (known-issue candidate in the 3e-3b handoff).
                return Err(DispatchError::Failed(format!(
                    "Failed query: {APPROVED_SQL}\nparams: {user},{session},action_recovery,approved"
                )));
            }
            let ids: Vec<String> = unresolved.iter().map(|r| r.id.clone()).collect();
            if reconcile_approved(db, user, session, &ids)
                .await
                .map_err(|e| db_failure(&e))?
                > 0
            {
                continue;
            }
        }
        let bookkeeping: Vec<String> = unresolved
            .iter()
            .filter(|r| r.tool_id == "plan")
            .map(|r| r.id.clone())
            .collect();
        acknowledge(db, user, session, &bookkeeping, "local-plan-bookkeeping")
            .await
            .map_err(|e| db_failure(&e))?;
        let conflicting: Vec<Pending> = unresolved
            .into_iter()
            .filter(|r| r.tool_id != "plan" && conflict(&r.tool_id, tool_id))
            .collect();
        if conflicting.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = conflicting.iter().map(|r| r.id.clone()).collect();
        if automatic_allowed(db, caller)
            .await
            .map_err(|e| db_failure(&e))?
        {
            let review_id = format!(
                "automatic-recovery:{}",
                uuid_v4(db).await.map_err(|e| db_failure(&e))?
            );
            acknowledge(db, user, session, &ids, &review_id)
                .await
                .map_err(|e| db_failure(&e))?;
            let mut details = json!({ "automatic": true, "policy": "preferences.autoApproveRecovery", "recordIds": ids, "replay": false });
            if let Some(p) = caller.metadata.get("pipelineId").filter(|p| p.is_string()) {
                details["pipelineId"] = p.clone();
            }
            // Node: logged, never fails the call (`.catch`).
            if let Err(err) = audit(
                db,
                user,
                "permission_granted",
                "action_recovery",
                &review_id,
                Some(session),
                &details,
            )
            .await
            {
                tracing::error!(%err, review_id, "Automatic recovery recorded in journal but audit write failed");
            }
            continue;
        }
        let decision = route_approval(
            db,
            caller,
            &crate::middleware::ApprovalCall::bare("action_recovery", "retry"),
            Level::Ask,
            None,
            None,
        )
        .await?;
        if decision.route != Route::AskHuman {
            return Err(DispatchError::RecoveryReview(format!(
                "Previous tool actions have uncertain outcomes. Check external state and obtain recovery approval before another mutation. {}",
                describe(&conflicting)
            )));
        }
        ask_person(db, caller, &conflicting, &ids, next_tool).await?;
    }
}

/// The attended recovery review of `reviewPending`: one prompt about the
/// `conflicting` actions; approved, they are acknowledged with its id.
async fn ask_person(
    db: &PgPool,
    caller: &Caller,
    conflicting: &[Pending],
    ids: &[String],
    next_tool: &str,
) -> Result<(), DispatchError> {
    let (user, session) = (&caller.user_id, &caller.session_id);
    let first = conflicting.first().map_or("", |r| r.tool_name.as_str());
    let args = json!({
        "warning": format!("The earlier actions listed below have no confirmed outcome. This is not a request for more retries and does not change the configured retry limit. This is separate from permission to run {next_tool}. Check their external state: changes may already exist. Approving permits further changes and may repeat earlier effects; rejecting leaves read-only checks available."),
        "previousActions": describe(conflicting),
        "nextTool": next_tool,
        "recoveryActionIds": ids,
    });
    let review = crate::approval::request(
        db,
        caller,
        "action_recovery",
        "retry",
        &args,
        &format!("Check earlier {first} outcome before continuing"),
    )
    .await?;
    if !crate::approval::wait(db, &review).await {
        return Err(DispatchError::RecoveryReview("Recovery approval was not granted. Do not repeat the uncertain actions. Read-only checks remain available.".into()));
    }
    // Acknowledge what the person saw; a newer uncertain action is asked
    // about on the next pass.
    acknowledge(db, user, session, ids, &review)
        .await
        .map_err(|e| db_failure(&e))
}

async fn uuid_v4(db: &PgPool) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT gen_random_uuid()::text")
        .fetch_one(db)
        .await
}

/// A started journal row; [`finish`] closes it.
#[derive(Debug)]
pub struct Started {
    pub id: String,
}

/// The lock, review and `started` row of `ActionRecovery.run`.
///
/// # Errors
/// A pending action needs review, or the journal cannot be written.
pub async fn begin(
    db: &PgPool,
    caller: &Caller,
    tool_id: &str,
    record_name: &str,
    args: &Map<String, Value>,
) -> Result<Started, DispatchError> {
    let resource = if WORKSPACE_TOOLS.contains(&tool_id) {
        "workspace"
    } else {
        tool_id
    };
    let key = json!([caller.user_id, caller.session_id, resource]).to_string();
    let lock = lock_for(key);
    let _held = lock.lock().await;
    review_pending(db, caller, tool_id, record_name).await?;
    let id = uuid_v4(db).await.map_err(|e| db_failure(&e))?;
    active(|a| a.insert(id.clone()));
    let meta = |k: &str| {
        caller
            .metadata
            .get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let inserted = sqlx::query(
        "INSERT INTO tool_actions (id, user_id, session_id, agent_id, tool_id, tool_name, argument_hash, status, pipeline_id, node_key, attempt_id)
         VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, 'started', $8, $9, $10)",
    )
    .bind(&id)
    .bind(&caller.user_id)
    .bind(&caller.session_id)
    .bind(&caller.agent_id)
    .bind(tool_id)
    .bind(record_name)
    .bind(argument_hash(args))
    .bind(meta("pipelineId"))
    .bind(meta("nodeKey"))
    .bind(meta("attemptId"))
    .execute(db)
    .await;
    if let Err(e) = inserted {
        active(|a| a.remove(&id));
        return Err(db_failure(&e));
    }
    Ok(Started { id })
}

/// How a journalled call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Uncertain,
    NotExecuted,
}

/// Whether a returned result leaves the outcome unknown. A shell command
/// that exited with a code and no signal has a definite outcome even when
/// it failed; one that died from a signal never does. (A pipeline run's
/// acknowledged timeouts are not ported: pipeline-stage shell calls are
/// refused before they run.)
#[must_use]
pub fn uncertain_result(tool_id: &str, result: &Value) -> bool {
    let is = |k: &str, v: &Value| result.get(k) == Some(v);
    let shell = tool_id == "shell";
    let shell_exited = shell
        && result
            .get("exitCode")
            .and_then(Value::as_f64)
            .is_some_and(|c| c.fract() == 0.0)
        && result.get("signal").is_none_or(Value::is_null);
    result.is_object()
        && (is("timedOut", &Value::Bool(true))
            || is("killed", &Value::Bool(true))
            || is("aborted", &Value::Bool(true))
            || (!shell_exited
                && (is("isError", &Value::Bool(true))
                    || is("success", &Value::Bool(false))
                    || is("outcome", &Value::from("error"))))
            || (shell && result.get("signal").is_some_and(Value::is_string)))
}

/// Known issue #27 (accepted deviation from Node): a shell command that
/// only timed out and has no external effects (a test, build or lint run,
/// or a read-only git query) is a retryable timeout, not an uncertain
/// external action: rerunning it is safe, so it never needs a recovery
/// review. Anything that may push, publish, deploy or write elsewhere
/// stays uncertain.
#[must_use]
pub fn retryable_timeout(tool_id: &str, args: &Map<String, Value>, result: &Value) -> bool {
    static SAFE: std::sync::LazyLock<Option<regress::Regex>> = std::sync::LazyLock::new(|| {
        regress::Regex::new(
            r"^\s*(?:cd\s+\S+\s*&&\s*)?(?:(?:[A-Z_][A-Z0-9_]*=\S*\s+)*)(?:cargo\s+(?:test|nextest\s+run|check|clippy|build|fmt\s+(?:--all\s+)?--check|bench)|npm\s+(?:test|run\s+(?:test|lint|typecheck|check|build|coverage))|npx\s+(?:vitest|jest|tsc|biome\s+check|eslint|playwright\s+test)|bun\s+test|pytest|python3?\s+-m\s+pytest|go\s+(?:test|vet|build)|make\s+(?:test|check|lint)|mvn\s+(?:-q\s+)?(?:test|verify)|gradle\s+test|git\s+(?:status|diff|log|show))\b",
        )
        .ok()
    });
    let timed_out = result.get("timedOut") == Some(&Value::Bool(true));
    let command = args.get("command").and_then(Value::as_str).unwrap_or("");
    let chained = [";", "|", "`", "$(", ">", "&&"]
        .iter()
        .filter(|op| command.contains(**op))
        .count();
    let only_cd_chain = chained == 1 && command.trim_start().starts_with("cd ");
    tool_id == "shell"
        && timed_out
        && (chained == 0 || only_cd_chain)
        && SAFE.as_ref().is_some_and(|re| re.find(command).is_some())
}

/// `repository.finish`; a failure is logged (the `started` row then gates
/// the next mutation, as in Node).
pub async fn finish(db: &PgPool, caller: &Caller, started: &Started, outcome: Outcome) {
    let status = match outcome {
        Outcome::Completed => "completed",
        Outcome::Uncertain => "uncertain",
        Outcome::NotExecuted => "not_executed",
    };
    let updated = sqlx::query(
        "UPDATE tool_actions SET status = $4, finished_at = now() WHERE id = $1::uuid AND user_id = $2 AND session_id = $3",
    )
    .bind(&started.id)
    .bind(&caller.user_id)
    .bind(&caller.session_id)
    .bind(status)
    .execute(db)
    .await;
    match updated {
        Ok(r) if r.rows_affected() > 0 => {}
        Ok(_) => tracing::error!(action_id = started.id, "Tool action record disappeared"),
        Err(err) => {
            tracing::error!(%err, action_id = started.id, "Could not record tool outcome; action remains uncertain");
        }
    }
    active(|a| a.remove(&started.id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_effect_free_timeouts_are_retryable_issue27() {
        let cmd = |c: &str| {
            json!({ "command": c })
                .as_object()
                .cloned()
                .unwrap_or_default()
        };
        let timed_out = json!({"timedOut": true, "exitCode": null, "signal": "SIGKILL"});
        for c in [
            "cargo test",
            "cd rust && cargo nextest run -p octipus-agent",
            "RUST_LOG=info cargo test --workspace",
            "npm test",
            "pytest -q",
        ] {
            assert!(retryable_timeout("shell", &cmd(c), &timed_out), "{c}");
        }
        for c in [
            "git push origin main",
            "gh pr create --fill",
            "cargo test && git push",
            "cargo test; curl -X POST https://x",
            "npm publish",
            "cargo test > /etc/x",
        ] {
            assert!(!retryable_timeout("shell", &cmd(c), &timed_out), "{c}");
        }
        assert!(!retryable_timeout(
            "shell",
            &cmd("cargo test"),
            &json!({"exitCode": 1})
        ));
        assert!(!retryable_timeout(
            "filesystem",
            &cmd("cargo test"),
            &timed_out
        ));
    }

    #[test]
    fn hashes_and_record_ids_match_node() {
        // sha256 of `{"a":[1,"x"],"b":null}` (Node: canonical() then createHash).
        let args = json!({"b": null, "a": [1, "x"]});
        assert_eq!(canonical(&args), r#"{"a":[1,"x"],"b":null}"#);
        assert_eq!(
            argument_hash(args.as_object().unwrap()),
            "854ef06dc57f5dfed10206344ab2d02e0b6c84b0e19436703a5afd0f1f9f2687"
        );
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let ctx = json!({"toolArguments": {"previousActions": format!("- filesystem__write_file at 2026-11-26T10:00:00.000Z: outcome unknown; record {}\n- x at nope: y; record {id}", id.to_uppercase())}});
        assert_eq!(
            recovery_action_ids("retry", true, &ctx),
            vec![id.to_owned()]
        );
        assert!(recovery_action_ids("retry", false, &ctx).is_empty());
        let snap = json!({"toolArguments": {"recoveryActionIds": [id, "nope"]}});
        assert!(recovery_action_ids("retry", true, &snap).is_empty());
        assert!(
            conflict("shell", "filesystem")
                && !conflict("notes", "filesystem")
                && conflict("mcp", "x")
        );
        assert!(
            uncertain_result("x", &json!({"success": false}))
                && !uncertain_result("x", &json!({"error": "x"}))
        );
        // A shell command that exited (even failing) is definite; a signal is not.
        assert!(
            !uncertain_result(
                "shell",
                &json!({"exitCode": 3, "signal": null, "outcome": "error"})
            ) && uncertain_result("x", &json!({"exitCode": 3, "outcome": "error"}))
                && uncertain_result(
                    "shell",
                    &json!({"exitCode": null, "signal": "SIGTERM", "killed": false})
                )
        );
    }
}
