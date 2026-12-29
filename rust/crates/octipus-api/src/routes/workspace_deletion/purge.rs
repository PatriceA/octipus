//! What happens to each table when a workspace is deleted, and the one
//! transaction that does it.

use std::path::Path;

use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use super::content::{self, Places, RECORDS, SCHEDULES, Target};
use crate::pipeline::Failure;

/// The rows of one table that belong to a deleted workspace.
#[derive(Clone, Copy, Debug)]
pub(super) enum Rule {
    /// Its rows go with a row of another table or with the workspace.
    Cascade,
    /// Delete the rows this condition names. `$W` is the workspace; the ids of
    /// everything that goes are in the table `going`.
    Delete(&'static str),
    /// [`Rule::Delete`] for a table that takes a row of a chat that is gone:
    /// done again once the last turn has ended.
    Late(&'static str),
    /// The rows stay.
    Keep,
}

use Rule::{Cascade, Delete, Keep, Late};

const OF_SESSION: &str = "session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')";
const OF_WORKSPACE: &str = "workspace_id = '$W'::uuid";

const OF_MAIL: &str = "message_id IN (SELECT id FROM going WHERE kind = 'mail_message')
         OR provider IN (SELECT 'imap:' || id FROM going WHERE kind = 'mail_account')";
const OF_MAILBOX: &str =
    "provider IN (SELECT 'imap:' || id FROM going WHERE kind = 'mail_account')";

/// Every table with something of a workspace in it, in the order they are
/// emptied. A table that is neither here nor in [`GLOBAL`] fails a test.
pub(super) const TABLES: &[(&str, Rule)] = &[
    // What waits to be sent or was announced.
    ("notifications", Late(
        "workspace_id = '$W'::uuid OR (user_id = '$U'::uuid AND EXISTS (SELECT 1 FROM jsonb_each_text(
            CASE jsonb_typeof(metadata) WHEN 'object' THEN metadata ELSE '{}' END) e JOIN going g ON g.id = e.value))")),
    ("channel_deliveries", Late(
        "user_id = '$U'::uuid AND EXISTS (SELECT 1 FROM jsonb_each_text(
            CASE jsonb_typeof(meta) WHEN 'object' THEN meta ELSE '{}' END) e JOIN going g ON g.id = e.value)")),
    ("background_jobs", Delete(OF_WORKSPACE)),
    ("index_backlog", Late(
        "workspace_id = '$W'::uuid OR source_id IN (SELECT id FROM going WHERE kind IN ('note', 'document', 'repo'))")),
    // What chats and their agents wrote.
    ("agent_approvals", Late(OF_SESSION)),
    ("permission_requests", Late(
        "workspace_id = '$W'::uuid OR session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')")),
    ("agent_events", Late(
        "workspace_id = '$W'::uuid OR session_id IN (SELECT id FROM going WHERE kind = 'session')")),
    ("context_turns", Late("session_id IN (SELECT id FROM going WHERE kind = 'session')")),
    ("tool_actions", Late("session_id IN (SELECT id FROM going WHERE kind = 'session')")),
    ("run_events", Late("run_id IN (SELECT id::uuid FROM going WHERE kind = 'session')")),
    ("verification_evidence", Late(
        "session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')
         OR pipeline_id IN (SELECT id::uuid FROM going WHERE kind = 'pipeline')")),
    ("task_state", Late(
        "workspace_id = '$W'::uuid OR session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')")),
    ("swarm_nodes", Late(
        "workspace_id = '$W'::uuid OR root_session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')")),
    ("trajectory_runs", Late(
        "workspace_id = '$W'::uuid OR root_session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')")),
    ("agents", Late(
        "workspace_id = '$W'::uuid OR session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')")),
    ("skill_selections", Late("scope IN (SELECT id FROM going WHERE kind = 'session')")),
    ("hook_thread_sessions", Late(OF_SESSION)),
    // Results of a schedule for every workspace that ran in its chats.
    ("hook_executions", Late(
        "EXISTS (SELECT 1 FROM (
             SELECT value FROM jsonb_each_text(CASE jsonb_typeof(result) WHEN 'object' THEN result ELSE '{}' END)
             UNION ALL SELECT value FROM jsonb_each_text(
                CASE jsonb_typeof(trigger_context->'agent') WHEN 'object' THEN trigger_context->'agent' ELSE '{}' END)) e
           JOIN going g ON g.id = e.value AND g.kind IN ('session', 'agent', 'pipeline'))")),
    // Entries.
    ("embeddings", Delete(
        "workspace_id = '$W'::uuid OR doc_id IN (SELECT id::uuid FROM going WHERE kind = 'document')
         OR repo_id IN (SELECT id::uuid FROM going WHERE kind = 'repo')
         OR source_id IN (SELECT 'note:' || id FROM going WHERE kind = 'note')")),
    ("knowledge_links", Delete(
        "workspace_id = '$W'::uuid OR from_id IN (SELECT id::uuid FROM going WHERE kind <> 'agent' AND kind <> 'swarm_node')")),
    ("case_links", Delete("entity_id IN (SELECT id::uuid FROM going WHERE kind <> 'agent' AND kind <> 'swarm_node')")),
    ("email_triage_labels", Delete(
        OF_MAIL)),
    ("email_handled", Delete(
        OF_MAIL)),
    ("email_index", Delete(OF_MAILBOX)),
    ("email_index_state", Delete(OF_MAILBOX)),
    ("email_snoozes", Delete(OF_MAILBOX)),
    ("mail_messages", Delete("id IN (SELECT id::uuid FROM going WHERE kind = 'mail_message')")),
    ("mail_accounts", Delete(OF_WORKSPACE)),
    ("scan_folders", Delete(OF_WORKSPACE)),
    ("documents", Delete(OF_WORKSPACE)),
    ("note_edit_proposals", Delete(OF_WORKSPACE)),
    ("note_revisions", Cascade),
    ("notes", Delete(OF_WORKSPACE)),
    ("tasks", Delete(OF_WORKSPACE)),
    ("task_lists", Delete(OF_WORKSPACE)),
    ("cases", Delete(OF_WORKSPACE)),
    ("records", Delete("id IN (SELECT id::uuid FROM going WHERE kind = 'record')")),
    ("record_types", Delete(OF_WORKSPACE)),
    ("contacts", Delete(OF_WORKSPACE)),
    ("memories", Delete(OF_WORKSPACE)),
    ("space_memory", Delete(OF_WORKSPACE)),
    ("artifacts", Delete(OF_WORKSPACE)),
    // The signed-in mail passwords are the server's rows, one per account.
    ("vault", Delete(
        "workspace_id = '$W'::uuid OR (user_id = 'system' AND scope = 'system' AND name IN
            (SELECT 'mail:' || id || ':' || side FROM going, unnest(ARRAY['incoming', 'outgoing']) side WHERE kind = 'mail_account'))")),
    ("hooks", Delete("id IN (SELECT id::uuid FROM going WHERE kind = 'hook')")),
    ("workspace_repos", Delete(OF_WORKSPACE)),
    ("docker_project_owners", Delete("workspace_id = '$W'")),
    ("spend_budgets", Delete("scope_kind = 'workspace' AND scope_ref = '$W'")),
    // The Companion, runs and, last, chats.
    ("companion_goals", Delete(OF_WORKSPACE)),
    ("companion_actions", Cascade),
    ("companion_activations", Cascade),
    ("companion_events", Cascade),
    ("companion_incidents", Cascade),
    ("companion_instructions", Cascade),
    ("companion_lookaround", Cascade),
    ("companion_reports", Cascade),
    ("companion_session_links", Cascade),
    ("companion_settings", Cascade),
    ("companion_stage_reservations", Cascade),
    ("companion_suggestions", Cascade),
    ("companion_wakes", Cascade),
    ("pipelines", Delete("id IN (SELECT id::uuid FROM going WHERE kind = 'pipeline')")),
    ("sessions", Delete(OF_WORKSPACE)),
    ("artifact_agent_refresh", Cascade),
    ("artifact_data_snapshots", Cascade),
    ("artifact_data_sources", Cascade),
    ("artifact_exports", Cascade),
    ("artifact_share_links", Cascade),
    ("artifact_transforms", Cascade),
    ("artifact_versions", Cascade),
    ("artifact_widgets", Cascade),
    ("companion_claims", Cascade),
    ("email_channel_messages", Cascade),
    ("form_links", Cascade),
    ("heartbeat_checks", Cascade),
    ("mail_raw", Cascade),
    ("scan_folder_files", Cascade),
    ("task_comments", Cascade),
    ("task_user_state", Cascade),
    ("compaction_entries", Cascade),
    ("file_leases", Cascade),
    ("group_channel_rooms", Cascade),
    ("inline_ui_blocks", Cascade),
    ("messages", Cascade),
    ("monitors", Cascade),
    ("pipeline_checkpoints", Cascade),
    ("pipeline_edges", Cascade),
    ("pipeline_nodes", Cascade),
    ("plan_items", Cascade),
    ("plugin_store", Cascade),
    ("plugin_store_usage", Cascade),
    ("room_feedback", Cascade),
    ("room_members", Cascade),
    ("room_modes", Cascade),
    ("room_reads", Cascade),
    ("self_changes", Cascade),
    ("session_file_products", Cascade),
    ("session_followups", Cascade),
    ("session_instructions", Cascade),
    ("session_pull_requests", Cascade),
    ("session_settle_log", Cascade),
    ("space_member_notices", Cascade),
    ("task_note_links", Cascade),
    ("workspace_invites", Cascade),
    ("workspace_members", Cascade),
    ("workspace_models", Cascade),
    ("workspace_project_repos", Cascade),
    ("workspace_projects", Cascade),
    ("workspace_settle_actions", Cascade),
    // What stays.
    // Who did what and when stays, without its texts.
    ("audit_log", Keep),
    // Numbers only.
    ("cleanup_audit_log", Keep),
    // Usage: spending limits are computed from it.
    ("cost_log", Keep),
    // The channel stays and is detached from the workspace.
    ("group_channels", Keep),
    // The deletion itself.
    ("workspace_deletions", Keep),
];

/// The tables without anything of a single workspace: of the server, of a
/// person or of an organisation. What was learned in a workspace and proposed
/// as a skill or noted in a profile belongs to the person.
#[cfg(test)]
pub(super) const GLOBAL: &[&str] = &[
    "api_tokens",
    "calendar_feeds",
    "capabilities",
    "channel_identities",
    "channel_link_codes",
    "companion_admission_mutex",
    "companion_claim_mutex",
    "conformance_runs",
    "context_hooks",
    "eval_runs",
    "federation_instances",
    "group_channel_feedback",
    "hidden_skills",
    "impersonation_sessions",
    "kv_queue",
    "kv_store",
    "model_config",
    "notification_destinations",
    "org_members",
    "org_sso_config",
    "organizations",
    "pipeline_templates",
    "plugin_items",
    "plugin_listing_pins",
    "plugin_marketplace_keys",
    "plugin_packages",
    "plugin_registry_state",
    "plugin_revocations",
    "plugin_update_notices",
    "profiles",
    "push_tokens",
    "recurring_tasks",
    "remote_spaces",
    "retention_policies",
    "roles",
    "settings",
    "skill_permissions",
    "skill_proposals",
    "skill_registry_installs",
    "skill_topic_assignments",
    "skills",
    "topics_config",
    "user_model_bindings",
    "user_quotas",
    "users",
    // The workspace itself goes last, by its own statement.
    "workspaces",
];

/// The ids of what goes, by kind.
const GOING: &[(&str, &str)] = &[
    ("session", "SELECT x.id::text FROM sessions x WHERE x.workspace_id = '$W'::uuid"),
    ("pipeline", "SELECT x.id::text FROM pipelines x WHERE x.workspace_id = '$W'::uuid
        OR x.session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')"),
    ("agent", "SELECT x.id FROM agents x WHERE x.workspace_id = '$W'::uuid
        OR x.session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')"),
    ("swarm_node", "SELECT x.id FROM swarm_nodes x WHERE x.workspace_id = '$W'::uuid
        OR x.root_session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')"),
    ("request", "SELECT x.id::text FROM agent_approvals x WHERE x.session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')
        UNION ALL SELECT x.id::text FROM permission_requests x WHERE x.workspace_id = '$W'::uuid
            OR x.session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')"),
    ("hook", "SELECT x.id::text FROM $SCHEDULES"),
    ("note", "SELECT x.id::text FROM notes x WHERE x.workspace_id = '$W'::uuid"),
    ("task", "SELECT x.id::text FROM tasks x WHERE x.workspace_id = '$W'::uuid"),
    ("document", "SELECT x.id::text FROM documents x WHERE x.workspace_id = '$W'::uuid"),
    ("artifact", "SELECT x.id::text FROM artifacts x WHERE x.workspace_id = '$W'::uuid"),
    ("record", "SELECT x.id::text FROM $RECORDS"),
    ("record_type", "SELECT x.id::text FROM record_types x WHERE x.workspace_id = '$W'::uuid"),
    ("case", "SELECT x.id::text FROM cases x WHERE x.workspace_id = '$W'::uuid"),
    ("contact", "SELECT x.id::text FROM contacts x WHERE x.workspace_id = '$W'::uuid"),
    ("memory", "SELECT x.id::text FROM memories x WHERE x.workspace_id = '$W'::uuid"),
    ("mail_account", "SELECT x.id::text FROM mail_accounts x WHERE x.workspace_id = '$W'::uuid"),
    ("mail_message", "SELECT x.id::text FROM mail_messages x WHERE x.workspace_id = '$W'::uuid
        OR x.account_id IN (SELECT id::uuid FROM going WHERE kind = 'mail_account')"),
    ("goal", "SELECT x.id::text FROM companion_goals x WHERE x.workspace_id = '$W'::uuid"),
    ("job", "SELECT x.id::text FROM background_jobs x WHERE x.workspace_id = '$W'::uuid"),
    ("secret", "SELECT x.id::text FROM vault x WHERE x.workspace_id = '$W'::uuid"),
    ("task_list", "SELECT x.id::text FROM task_lists x WHERE x.workspace_id = '$W'::uuid"),
    ("scan_folder", "SELECT x.id::text FROM scan_folders x WHERE x.workspace_id = '$W'::uuid"),
    ("repo", "SELECT x.id::text FROM workspace_repos x WHERE x.workspace_id = '$W'::uuid"),
];

/// Before the deletes: rows elsewhere that name something that goes.
const DETACH: &[&str] = &[
    // An older fact this workspace's replaced would come back as the current one.
    "UPDATE memories SET valid_until = now() WHERE valid_until IS NULL AND workspace_id IS DISTINCT FROM '$W'::uuid
        AND superseded_by IN (SELECT id::uuid FROM going WHERE kind = 'memory')",
    "UPDATE knowledge_links SET to_id = NULL, to_type = NULL, updated_at = date_trunc('milliseconds', clock_timestamp())
      WHERE workspace_id IS DISTINCT FROM '$W'::uuid
        AND to_id IN (SELECT id::uuid FROM going WHERE kind <> 'agent' AND kind <> 'swarm_node')",
    "UPDATE contacts SET organization_id = NULL, updated_at = date_trunc('milliseconds', clock_timestamp())
      WHERE workspace_id IS DISTINCT FROM '$W'::uuid
        AND organization_id IN (SELECT id::uuid FROM going WHERE kind = 'contact')",
    "UPDATE artifact_agent_refresh SET session_id = NULL WHERE session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')",
    "UPDATE note_edit_proposals SET session_id = NULL WHERE workspace_id <> '$W'::uuid
        AND session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')",
];

/// The details of an audit row that say what was done, not its texts.
const AUDIT_KEPT: &[&str] = &[
    "taskId",
    "op",
    "change",
    "actor",
    "runId",
    "adminResolution",
    "requesterUserId",
    "requesterSessionId",
    "resolvedBy",
    "authorizationSource",
    "toolId",
    "agentId",
    "pipelineId",
    "automatic",
    "event",
    "from",
    "to",
    "durationMs",
    "iterations",
    "iteration",
    "elapsedMs",
    "totalTokensUsed",
    "duration",
    "model",
    "role",
    "credentialType",
    "scope",
    "method",
    "status",
    "statusCode",
    "impersonate",
    "targetUserId",
    "actorUserId",
    "mirroredFromTarget",
    "recordIds",
];

fn fill(sql: &str, t: &Target) -> AssertSqlSafe<String> {
    // Both are uuids the database printed.
    AssertSqlSafe(
        sql.replace("$SCHEDULES", SCHEDULES)
            .replace("$RECORDS", RECORDS)
            .replace("$1::uuid", "'$W'::uuid")
            .replace("$W", &t.id)
            .replace("$U", &t.user_id),
    )
}

async fn run(c: &mut PgConnection, sql: &str, t: &Target) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(fill(sql, t))
        .persistent(false)
        .execute(c)
        .await?
        .rows_affected())
}

async fn texts(c: &mut PgConnection, sql: &str, t: &Target) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(fill(sql, t))
        .persistent(false)
        .fetch_all(c)
        .await
}

/// What the purge leaves to do once it is committed.
pub(super) struct Purged {
    pub sessions: Vec<String>,
    pub artifacts: Vec<String>,
    /// `(id, channel type, chat)` of the detached channels.
    pub channels: Vec<(String, String, String)>,
}

const NEW_GOING: &str = "CREATE TEMP TABLE going (kind text NOT NULL, id text NOT NULL, PRIMARY KEY (id, kind)) ON COMMIT DROP";

/// Another workspace's project lists the folder: the repository and its index
/// move there.
async fn move_repos(c: &mut PgConnection, t: &Target) -> Result<(), Failure> {
    let moved = texts(c,
        "UPDATE workspace_repos x SET workspace_id = o.workspace_id FROM (
           SELECT DISTINCT ON (r.id) r.id, p.workspace_id FROM workspace_repos r
             JOIN workspace_project_repos p ON p.root_path = r.root_path AND p.workspace_id <> r.workspace_id
             JOIN workspaces w ON w.id = p.workspace_id AND w.user_id = r.user_id AND w.kind = 'personal'
            WHERE r.workspace_id = '$W'::uuid ORDER BY r.id, w.is_default DESC, w.created_at, w.id) o
          WHERE x.id = o.id RETURNING x.id::text", t).await?;
    sqlx::query(
        "UPDATE embeddings e SET workspace_id = r.workspace_id FROM workspace_repos r
          WHERE r.id = e.repo_id AND r.id::text = ANY($1)",
    )
    .bind(&moved)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE index_backlog b SET workspace_id = r.workspace_id FROM workspace_repos r
          WHERE b.kind = 'repo' AND b.source_id = r.id::text AND r.id::text = ANY($1)",
    )
    .bind(&moved)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The ids of everything that goes, in the temporary table `going`.
async fn collect(c: &mut PgConnection, t: &Target) -> Result<(), Failure> {
    sqlx::query(NEW_GOING)
        .persistent(false)
        .execute(&mut *c)
        .await?;
    for (kind, ids) in GOING {
        run(c, &format!("INSERT INTO going (kind, id) SELECT '{kind}', i.id FROM ({ids}) i (id) ON CONFLICT DO NOTHING"), t).await?;
    }
    run(
        c,
        "INSERT INTO going (kind, id) VALUES ('workspace', '$W')",
        t,
    )
    .await?;
    run(c, "ANALYZE going", t).await?;
    Ok(())
}

/// The audit log stays without the content of the workspace.
async fn blank_audit(c: &mut PgConnection, t: &Target) -> Result<(), Failure> {
    sqlx::query(fill(
        "UPDATE audit_log a SET details = coalesce((SELECT jsonb_object_agg(d.key, d.value) FROM jsonb_each(a.details) d
              WHERE d.key = ANY($1)), '{}')
          WHERE jsonb_typeof(a.details) = 'object' AND (a.workspace_id = '$W'::uuid
             OR a.session_id IN (SELECT id::uuid FROM going WHERE kind = 'session')
             OR a.resource_id IN (SELECT id FROM going WHERE kind <> 'workspace'))",
        t,
    ))
    .bind(AUDIT_KEPT)
    .persistent(false)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Delete everything of the workspace in one transaction, and note in `work`
/// which files are left.
pub(super) async fn purge(db: &PgPool, t: &Target, places: &Places) -> Result<Purged, Failure> {
    // It reads every message there is, so not while others wait for the lock.
    // Nothing in the workspace writes one any more.
    let kept = kept_files(&mut *db.acquire().await?, t).await?;
    let mut tx = db.begin().await?;
    // From here an insert into the workspace waits, and then fails.
    let there: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid FOR UPDATE",
    )
    .bind(&t.id)
    .bind(&t.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if there.as_deref() != Some("deleting") {
        return Err(Failure::internal(format!(
            "The workspace is not being deleted: {there:?}"
        )));
    }
    let c = &mut *tx;
    move_repos(c, t).await?;
    collect(c, t).await?;
    let work = work(c, t, places, &kept).await?;
    let sessions = texts(
        c,
        "SELECT id FROM going WHERE kind = 'session' ORDER BY id",
        t,
    )
    .await?;
    let artifacts = texts(
        c,
        "SELECT id FROM going WHERE kind = 'artifact' ORDER BY id",
        t,
    )
    .await?;
    let channels: Vec<(String, String, String)> = sqlx::query_as(
        "UPDATE group_channels SET workspace_id = NULL WHERE workspace_id = $1::uuid
         RETURNING id::text, channel_type, channel_id",
    )
    .bind(&t.id)
    .fetch_all(&mut *c)
    .await?;
    for sql in DETACH {
        run(c, sql, t).await?;
    }
    blank_audit(c, t).await?;

    let mut deleted = serde_json::Map::new();
    for (table, rule) in TABLES {
        if let Delete(rows) | Late(rows) = rule {
            let n = run(c, &format!("DELETE FROM {table} WHERE {rows}"), t).await?;
            if n > 0 {
                deleted.insert((*table).to_owned(), n.into());
            }
        }
    }
    remains(c, t).await?;
    run(
        c,
        "DELETE FROM workspaces WHERE id = '$W'::uuid AND kind = 'deleting'",
        t,
    )
    .await?;
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         SELECT $2, 'workspace_deleted', 'workspace', $1, jsonb_build_object('agreed', counts, 'deleted', $3::jsonb)
           FROM workspace_deletions WHERE workspace_id = $1::uuid",
    )
    .bind(&t.id)
    .bind(&t.user_id)
    .bind(Value::Object(deleted).to_string())
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE workspace_deletions SET state = 'files', files_at = now(), tried_at = NULL, attempts = 0, work = work || $2::jsonb, last_error = NULL
          WHERE workspace_id = $1::uuid",
    )
    .bind(&t.id)
    .bind(work.to_string())
    .execute(&mut *c)
    .await?;
    tx.commit().await?;
    Ok(Purged {
        sessions,
        artifacts,
        channels,
    })
}

/// A table that still has a row of the workspace would hand it to every other
/// workspace when the workspace goes: then nothing is deleted.
async fn remains(c: &mut PgConnection, t: &Target) -> Result<(), Failure> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT c.table_name::text FROM information_schema.columns c
           JOIN information_schema.tables b USING (table_schema, table_name)
          WHERE c.table_schema = 'public' AND c.column_name = 'workspace_id' AND b.table_type = 'BASE TABLE'",
    )
    .fetch_all(&mut *c)
    .await?;
    for table in tables {
        let rule = TABLES.iter().find(|(name, _)| *name == table);
        if matches!(rule, Some((_, Cascade | Keep))) {
            continue;
        }
        let left = texts(
            c,
            &format!("SELECT 1::text FROM \"{table}\" WHERE workspace_id::text = '$W' LIMIT 1"),
            t,
        )
        .await?;
        if !left.is_empty() {
            return Err(Failure::internal(format!(
                "Entries of the workspace are left in {table}"
            )));
        }
    }
    Ok(())
}

/// Files in `.octipus` that anything which stays names, as
/// `others(name)`: chats, goals, notes, artifacts, tasks with their comments,
/// memory facts, records and schedules.
const OTHERS: &str = "others AS MATERIALIZED (
           SELECT 'attachments/' || id AS name FROM sessions WHERE workspace_id IS DISTINCT FROM '$W'::uuid
           UNION SELECT rtrim(m[1], '.') FROM (
               SELECT o.body FROM (
                   SELECT concat_ws(' ', x.content, x.metadata::text, x.tool_calls::text) AS body
                     FROM messages x JOIN sessions s ON s.id = x.session_id WHERE s.workspace_id IS DISTINCT FROM '$W'::uuid
                   UNION ALL SELECT concat_ws(' ', title, body, frontmatter::text) FROM notes WHERE workspace_id IS DISTINCT FROM '$W'::uuid
                   UNION ALL SELECT concat_ws(' ', v.html_template, v.css, v.schema_json) FROM artifact_versions v
                     JOIN artifacts a ON a.id = v.artifact_id WHERE a.workspace_id IS DISTINCT FROM '$W'::uuid
                   UNION ALL SELECT concat_ws(' ', title, notes, source_ref::text) FROM tasks WHERE workspace_id IS DISTINCT FROM '$W'::uuid
                   UNION ALL SELECT k.body FROM task_comments k JOIN tasks x ON x.id = k.task_id
                    WHERE x.workspace_id IS DISTINCT FROM '$W'::uuid
                   UNION ALL SELECT concat_ws(' ', content, source_quote) FROM memories WHERE workspace_id IS DISTINCT FROM '$W'::uuid
                   UNION ALL SELECT concat_ws(' ', title, data::text) FROM records WHERE workspace_id IS DISTINCT FROM '$W'::uuid
                      AND type_id NOT IN (SELECT id FROM record_types WHERE workspace_id = '$W'::uuid)
                   UNION ALL SELECT concat_ws(' ', description, trigger_config::text, action_config::text) FROM hooks WHERE workspace_id IS DISTINCT FROM '$W'::uuid) o
                WHERE strpos(o.body, '.octipus/') > 0
               UNION ALL SELECT g.attachments::text FROM companion_goals g WHERE g.workspace_id <> '$W'::uuid
               UNION ALL SELECT f.file_refs::text FROM session_followups f JOIN sessions s ON s.id = f.session_id
                WHERE s.workspace_id IS DISTINCT FROM '$W'::uuid) b,
             regexp_matches(b.body, '[.]octipus/((?:attachments|tool-output|media/[a-z]+)/[A-Za-z0-9_.-]+)', 'g') m)";

/// The files Octipus kept for the workspace's chats, as paths in `.octipus`:
/// uploads by the folder of a chat or a message, long tool results and the
/// images and speech it made. Only what Octipus itself wrote down names one: a
/// chat can show the name of anybody's file. A branch of a chat shares them,
/// so one in [`OTHERS`] stays.
pub(super) async fn kept_files(
    c: &mut PgConnection,
    t: &Target,
) -> Result<Vec<String>, sqlx::Error> {
    let sql = format!(
        "WITH mine AS MATERIALIZED (SELECT id FROM sessions WHERE workspace_id = '$W'::uuid),
         said AS MATERIALIZED (SELECT x.role, x.content, x.metadata FROM messages x JOIN mine ON mine.id = x.session_id),
         named AS (
           SELECT 'attachments/' || id AS name FROM mine
           UNION SELECT m[1] FROM (
               SELECT f->>'path' AS path FROM said, jsonb_array_elements(
                   CASE jsonb_typeof(metadata->'attachments') WHEN 'array' THEN metadata->'attachments' ELSE '[]' END) f
               UNION ALL SELECT f->>'path' FROM companion_goals g, jsonb_array_elements(
                   CASE jsonb_typeof(g.attachments) WHEN 'array' THEN g.attachments ELSE '[]' END) f
                WHERE g.workspace_id = '$W'::uuid) p,
             regexp_matches(p.path, '(?:^|/)[.]octipus/(attachments/[^/]+|media/[a-z]+/[^/]+)') m
           UNION SELECT m[1] FROM said, regexp_matches(content,
             '[[]Voice note kept at [.]octipus/(attachments/[0-9a-f-]{{36}})/', 'g') m WHERE role = 'user'
           UNION SELECT m[1] FROM said, regexp_matches(content,
             '[.]octipus/(tool-output/[A-Za-z0-9_-]+[.]txt) — read or grep that file', 'g') m WHERE role = 'tool'
           UNION SELECT m[1] FROM said, regexp_matches(content,
             'spillPath[^/]{{1,8}}/[^\"]*[.]octipus/(tool-output/[A-Za-z0-9_-]+[.]txt)', 'g') m WHERE role = 'tool'),
         {OTHERS}
         SELECT name FROM named n WHERE NOT EXISTS (SELECT 1 FROM others o WHERE o.name = n.name) ORDER BY 1"
    );
    texts(c, &sql, t).await
}

/// Those of `kept`, `documents` and `indexed` that something names by now: a
/// name is not unique, and a folder can come back.
pub(super) async fn used_again(
    c: &mut PgConnection,
    t: &Target,
    kept: &[&str],
    paths: &[&str],
) -> Result<Vec<String>, sqlx::Error> {
    let mut used: Vec<String> = sqlx::query_scalar(
        "SELECT p FROM unnest($1::text[]) p WHERE p IN (SELECT storage_path FROM documents)
            OR p IN (SELECT root_path FROM workspace_project_repos) OR p IN (SELECT root_path FROM workspace_repos)",
    )
    .bind(paths)
    .fetch_all(&mut *c)
    .await?;
    if !kept.is_empty() {
        let sql = format!("WITH {OTHERS} SELECT name FROM others WHERE name = ANY($1)")
            .replace("$W", &t.id);
        used.extend(
            sqlx::query_scalar::<_, String>(AssertSqlSafe(sql))
                .bind(kept)
                .fetch_all(c)
                .await?,
        );
    }
    Ok(used)
}

/// What the file step and the later pass need to know, once the rows are gone.
async fn work(
    c: &mut PgConnection,
    t: &Target,
    places: &Places,
    kept: &[String],
) -> Result<Value, Failure> {
    let folders = content::worked_folders(c, &t.id, places).await?;
    let documents = texts(c,
        "SELECT DISTINCT x.storage_path FROM documents x WHERE x.workspace_id = '$W'::uuid AND x.storage_path <> ''
           AND NOT EXISTS (SELECT 1 FROM documents o WHERE o.storage_path = x.storage_path AND o.workspace_id IS DISTINCT FROM '$W'::uuid)
         ORDER BY 1", t).await?;
    let keep = content::kept_folders(c, &t.id, places).await?;
    let trajectories = texts(
        c,
        "SELECT DISTINCT jsonl_path FROM trajectory_runs WHERE workspace_id = '$W'::uuid
            OR root_session_id IN (SELECT id::uuid FROM going WHERE kind = 'session') ORDER BY 1",
        t,
    )
    .await?;
    let indexed = texts(c,
        "SELECT p.root_path FROM (SELECT root_path FROM workspace_project_repos WHERE workspace_id = '$W'::uuid
            UNION SELECT root_path FROM workspace_repos WHERE workspace_id = '$W'::uuid) p
          WHERE NOT EXISTS (SELECT 1 FROM workspace_project_repos o WHERE o.root_path = p.root_path AND o.workspace_id <> '$W'::uuid)
            AND NOT EXISTS (SELECT 1 FROM workspace_repos o WHERE o.root_path = p.root_path AND o.workspace_id IS DISTINCT FROM '$W'::uuid)
          ORDER BY 1", t).await?;
    let going: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, id FROM going WHERE kind NOT IN ('swarm_node', 'mail_message') ORDER BY kind, id",
    )
    .persistent(false)
    .fetch_all(&mut *c)
    .await?;
    Ok(json!({
        "homes": places.homes(&t.id), "keep": keep, "documentsRoot": places.documents_root, "documents": documents,
        "bundles": places.bundles, "folders": folders, "kept": kept,
        "trajectories": trajectories, "indexed": indexed,
        "worktrees": content::worktrees(c, &t.id).await?, "going": going,
    }))
}

/// Once more, a while after the last step: what a turn that was just ending
/// still wrote into tables that take a row of a chat that is gone.
pub(super) async fn late(
    db: &PgPool,
    t: &Target,
    going: &[(String, String)],
) -> Result<u64, sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(NEW_GOING)
        .persistent(false)
        .execute(&mut *tx)
        .await?;
    let (kinds, ids): (Vec<&str>, Vec<&str>) =
        going.iter().map(|(k, i)| (k.as_str(), i.as_str())).unzip();
    sqlx::query("INSERT INTO going (kind, id) SELECT * FROM unnest($1::text[], $2::text[]) ON CONFLICT DO NOTHING")
        .bind(kinds)
        .bind(ids)
        .persistent(false)
        .execute(&mut *tx)
        .await?;
    let mut deleted = 0;
    for (table, rule) in TABLES {
        if let Late(rows) = rule {
            deleted += run(&mut tx, &format!("DELETE FROM {table} WHERE {rows}"), t).await?;
        }
    }
    tx.commit().await?;
    Ok(deleted)
}

/// The repository a worktree belongs to, from the link git keeps in it, which
/// can be relative to the worktree.
pub(super) fn repo_of(worktree: &Path) -> Option<std::path::PathBuf> {
    let link = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let git = worktree.join(link.trim().strip_prefix("gitdir: ")?);
    let dot_git = std::fs::canonicalize(git.parent()?.parent()?).ok()?;
    dot_git
        .ends_with(".git")
        .then(|| dot_git.parent().map(Path::to_owned))?
}
