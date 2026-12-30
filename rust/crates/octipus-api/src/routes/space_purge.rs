use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Postgres, Transaction};

use super::{Out, Sp, audit};

/// Session dependants without a cascading foreign key, in deletion order.
const SESSION_TABLES: &[(&str, &str)] = &[
    ("agent_approvals", "session_id"),
    ("agent_events", "session_id"),
    ("agents", "session_id"),
    ("hooks", "session_id"),
    ("permission_requests", "session_id"),
    ("pipelines", "session_id"),
    ("run_events", "run_id"),
    ("swarm_nodes", "root_session_id"),
    ("task_state", "session_id"),
    ("tool_actions", "session_id"),
    ("trajectory_runs", "root_session_id"),
    ("verification_evidence", "session_id"),
];

/// The workspace registry's purge='delete' tables. Delete records before
/// their types and sessions after workspace-owned rows.
const WORKSPACE_TABLES: &[&str] = &[
    "agent_events",
    "agents",
    "artifacts",
    "background_jobs",
    "cases",
    "companion_goals",
    "companion_instructions",
    "companion_reports",
    "companion_settings",
    "contacts",
    "documents",
    "file_leases",
    "embeddings",
    "hooks",
    "index_backlog",
    "knowledge_links",
    "mail_accounts",
    "mail_messages",
    "memories",
    "notes",
    "note_edit_proposals",
    "note_revisions",
    "notifications",
    "permission_requests",
    "pipelines",
    "plugin_store",
    "plugin_store_usage",
    "skill_selections",
    "skill_proposals",
    "skills",
    "records",
    "record_types",
    "scan_folders",
    "space_memory",
    "space_member_notices",
    "space_change_calls",
    "space_changes",
    "space_connection_tools",
    "space_connections",
    "swarm_nodes",
    "task_state",
    "tasks",
    "task_lists",
    "trajectory_runs",
    "vault",
    "workspace_invites",
    "workspace_members",
    "workspace_repos",
];

pub(super) async fn run(
    sp: &Sp<'_>,
    mut tx: Transaction<'_, Postgres>,
    actor: &str,
    id: &str,
) -> Out<Value> {
    let mut deleted = BTreeMap::new();
    for (table, column) in SESSION_TABLES {
        let count = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE {column}::text IN
             (SELECT id::text FROM sessions WHERE workspace_id = $1::uuid)"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        deleted.insert(*table, count);
    }
    let groups: Vec<(String, String, String)> = sqlx::query_as(
        "UPDATE group_channels SET workspace_id = NULL WHERE workspace_id = $1::uuid
         RETURNING id::text, channel_type, channel_id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    deleted.insert("group_channels (detached)", groups.len() as u64);

    // The registry includes both legacy text ids and native UUID columns.
    for table in WORKSPACE_TABLES {
        let count = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE workspace_id::text = $1"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        *deleted.entry(*table).or_default() += count;
    }
    let sessions: Vec<String> =
        sqlx::query_scalar("DELETE FROM sessions WHERE workspace_id = $1::uuid RETURNING id::text")
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
    deleted.insert("sessions", sessions.len() as u64);
    let budgets = sqlx::query(
        "DELETE FROM spend_budgets WHERE scope_kind IN ('space', 'space_member')
         AND scope_ref::text = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    deleted.insert("spend_budgets", budgets);

    for table in WORKSPACE_TABLES
        .iter()
        .copied()
        .chain(["sessions", "group_channels"])
    {
        let remains: bool = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT EXISTS(SELECT 1 FROM {table} WHERE workspace_id::text = $1)"
        )))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if remains {
            return Err(crate::pipeline::Failure::internal(format!(
                "Workspace references remain in {table} after purge"
            ))
            .into());
        }
    }
    audit(
        &mut tx,
        actor,
        "space_purged",
        id,
        None,
        json!({ "deleted": deleted }),
    )
    .await?;
    sqlx::query("DELETE FROM workspaces WHERE id = $1::uuid AND kind = 'shared'")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    super::super::sessions::sessions_removed(sp.state, &sessions);
    for (group, kind, chat) in groups {
        super::super::channels::group_store::invalidate_group(&kind, &chat, &group);
    }
    let mut leftovers = Vec::new();
    for root in storage_roots(sp) {
        if let Err(err) = remove_directory(&root, id).await {
            let path = root.join(id);
            tracing::error!(%err, %id, ?path, "Purged space directory was not removed");
            leftovers.push(path);
        }
    }
    Ok(json!({ "workspaceId": id, "deleted": deleted, "leftoverDirectories": leftovers }))
}

fn storage_roots(sp: &Sp<'_>) -> [PathBuf; 2] {
    let base = |key, fallback| {
        let raw = sp
            .settings
            .service
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(fallback);
        let configured = PathBuf::from(raw).join("spaces");
        std::path::absolute(&configured).unwrap_or(configured)
    };
    [
        base("workspace.rootPath", "./workspace"),
        base("workspace.documentsPath", "./workspace/documents"),
    ]
}

/// Retry directory removals from committed purges. A recorded purge provides
/// evidence that a directory belonged to a space the owner chose to delete.
pub(super) async fn cleanup(sp: &Sp<'_>) -> Out<()> {
    for root in storage_roots(sp) {
        let mut entries = match tokio::fs::symlink_metadata(&root).await {
            Ok(meta) if meta.is_dir() => tokio::fs::read_dir(&root)
                .await
                .map_err(|error| crate::pipeline::Failure::internal(error.to_string()))?,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(crate::pipeline::Failure::internal(error.to_string()).into()),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| crate::pipeline::Failure::internal(error.to_string()))?
        {
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .filter(|id| crate::pipeline::workspace::is_uuid(id))
            else {
                continue;
            };
            let committed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM audit_log WHERE action = 'space_purged' AND workspace_id = $1::uuid)
                 AND NOT EXISTS(SELECT 1 FROM workspaces WHERE id = $1::uuid)",
            )
            .bind(id)
            .fetch_one(sp.db)
            .await?;
            if committed && let Err(error) = remove_directory(&root, id).await {
                tracing::warn!(%error, %id, ?root, "Purged space directory cleanup failed");
            }
        }
    }
    Ok(())
}

async fn remove_directory(root: &Path, id: &str) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(root).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::other(
                "space directory root is not a directory",
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    }
    match tokio::fs::remove_dir_all(root.join(id)).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
