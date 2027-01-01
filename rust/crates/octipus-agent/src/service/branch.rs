//! A new chat that starts from a message of another one: a copy of the
//! conversation up to and including that message. The original stays as it is.
//!
//! The copy holds what the next turn needs and what guards it: the rows, the
//! interactive answers in them, the project and model settings, the summary
//! and native snapshot of the copied part, and the protection level and flow
//! label. The files the messages name stay where they are, in the workspace
//! both chats read. What belongs to a run (CLI conversations, plans, monitors,
//! offers) is not copied.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

use super::replace::{IN_CONVERSATION, Session, cut_snapshot, session};
use super::store::{MessageCursor, began_without_instructions, generation_of};
use crate::session_compaction::{checkpoint_of, through_of};

/// The settings of a session that hold for a branch of it. The rest of a
/// context is the state of one conversation's runs.
const KEPT: [&str; 8] = [
    "devMode",
    "projectPath",
    "projectName",
    "executionEnvironmentId",
    "cliOverrides",
    "planMode",
    "tokenBudget",
    "modelChoice",
];
/// Conversations that are not only the user's own chat.
const NOT_A_CHAT: [&str; 3] = ["companionSupervisor", "companionMaintenance", "remoteRoom"];
/// `sessions.title` of a branch.
/// What the title of a branched chat ends with.
pub const SUFFIX: &str = " (branch)";

const NOT_FOUND: &str = "This message is no longer in the chat. Reload the chat and try again.";
const CLEARED: &str = "This message is from before the conversation was cleared.";
const NOT_YOURS_ALONE: &str = "Only a chat of your own can be branched, not this conversation.";

/// Why there is no branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchError {
    /// The reason, for the user.
    Refused(&'static str),
    /// The store failed.
    Failed(String),
}

impl From<String> for BranchError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl From<sqlx::Error> for BranchError {
    fn from(e: sqlx::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

fn is_set(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null | Value::Bool(false)))
}

fn branch_title(title: Option<String>) -> Option<String> {
    title.map(|t| {
        // A generic title is replaced by the next turn, which names the chat.
        if super::is_generic_title(&t) || t.ends_with(SUFFIX) {
            t
        } else {
            t + SUFFIX
        }
    })
}

/// The chat's native snapshot as far as the branch goes, still naming the
/// original's rows. `None` when it cannot be cut there: the branch's next
/// turn then reads the stored rows.
fn snapshot_until(
    s: &Session,
    generation: &str,
    keeps_checkpoint: bool,
    last: &MessageCursor,
    next: Option<&str>,
    acknowledged_is_copied: bool,
) -> Option<Value> {
    let checkpoint = checkpoint_of(&s.context, generation);
    let entry = checkpoint.and_then(|c| c.get("entryId"));
    let native = s
        .native
        .clone()
        .filter(|n| n["generation"] == generation && n.get("checkpointId") == entry)
        .filter(|_| keeps_checkpoint || checkpoint.is_none())?;
    if acknowledged_is_copied {
        return Some(native);
    }
    cut_snapshot(native, next?, Some(last))
}

/// Points a snapshot of the original at the branch's rows.
fn renamed(mut snapshot: Value, ids: &HashMap<&str, String>) -> Option<Value> {
    let acknowledged = snapshot.pointer("/acknowledged/id")?.as_str()?;
    snapshot["acknowledged"]["id"] = json!(ids.get(acknowledged)?);
    for message in snapshot["messages"].as_array_mut()? {
        let Some(new) = message["sourceMessageId"].as_str().and_then(|s| ids.get(s)) else {
            continue;
        };
        message["sourceMessageId"] = json!(new);
    }
    snapshot["generation"] = json!("");
    Some(snapshot)
}

/// Starts a chat of the same user in the same workspace with the conversation
/// of `session_id` up to and including `message_id`, and returns its id.
/// Whether the user may read `session_id` is the caller's to check;
/// `raised_level` is the protection level this process raised it to, which may
/// not be stored yet.
///
/// # Errors
/// [`BranchError::Refused`] when there is nothing to branch from there.
#[allow(clippy::too_many_lines)] // one transaction, in the order of its rows
pub async fn branch(
    pool: &PgPool,
    session_id: &str,
    message_id: &str,
    raised_level: Option<i64>,
) -> Result<String, BranchError> {
    if uuid::Uuid::parse_str(message_id).is_err() {
        return Err(BranchError::Refused(NOT_FOUND));
    }
    let mut tx = pool.begin().await?;
    // Locked: a running turn of the original stores its next row afterwards.
    let s = session(&mut tx, session_id, true).await?;
    if NOT_A_CHAT.iter().any(|k| is_set(s.context.get(*k))) {
        return Err(BranchError::Refused(NOT_YOURS_ALONE));
    }
    let generation = generation_of(&s.context);
    let chosen: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT coalesce({IN_CONVERSATION}, false) FROM messages m
          WHERE m.session_id = $1::uuid AND m.id = $4::uuid
            AND coalesce(m.metadata->>'visibility', 'visible') <> 'internal'"
    )))
    .bind(session_id)
    .bind(&generation)
    .bind(s.cleared_at())
    .bind(message_id)
    .fetch_optional(&mut *tx)
    .await?;
    match chosen {
        None => return Err(BranchError::Refused(NOT_FOUND)),
        Some(false) => return Err(BranchError::Refused(CLEARED)),
        Some(true) => {}
    }

    // Oldest first; whether a turn reads the row, and whether it is copied.
    let rows: Vec<(String, String, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT m.id::text, to_char(m.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                m.role IN ('user', 'assistant'), (m.created_at, m.id) <= (t.created_at, t.id)
           FROM messages m, messages t
          WHERE m.session_id = $1::uuid AND {IN_CONVERSATION} AND t.id = $4::uuid
          ORDER BY m.created_at, m.id"
    )))
    .bind(session_id)
    .bind(&generation)
    .bind(s.cleared_at())
    .bind(message_id)
    .fetch_all(&mut *tx)
    .await?;
    let copied: Vec<_> = rows.iter().filter(|r| r.3).collect();
    // Rows of one instant are in the order of their ids, so the new ids are
    // in the order of the rows.
    let mut new_ids: Vec<uuid::Uuid> = copied.iter().map(|_| uuid::Uuid::new_v4()).collect();
    new_ids.sort_unstable();
    let old: Vec<&str> = copied.iter().map(|r| r.0.as_str()).collect();
    let new: Vec<String> = new_ids.iter().map(ToString::to_string).collect();
    let ids: HashMap<&str, String> = old.iter().copied().zip(new.iter().cloned()).collect();

    // A summary that reaches past the message holds what the branch leaves
    // out: its next turn reads the rows instead (and may summarize them anew).
    let checkpoint = checkpoint_of(&s.context, &generation);
    let through = checkpoint.and_then(through_of).map(|t| t.0);
    let checkpoint = checkpoint
        .filter(|_| through.is_some_and(|t| ids.contains_key(t)))
        .map(|c| {
            let mut c = c.clone();
            c["generation"] = json!("");
            c["through"]["id"] = json!(through.and_then(|t| ids.get(t)));
            c
        });
    let last = copied.iter().rev().find(|r| r.2).map(|r| MessageCursor {
        id: r.0.clone(),
        created_at: r.1.clone(),
    });
    let next = rows.iter().find(|r| r.2 && !r.3).map(|r| r.0.as_str());
    let acknowledged = s
        .native
        .as_ref()
        .and_then(|n| n.pointer("/acknowledged/id"))
        .and_then(Value::as_str);
    let snapshot = match &last {
        // The row the summary ends with is not read after it.
        Some(last) if through != Some(last.id.as_str()) => snapshot_until(
            &s,
            &generation,
            checkpoint.is_some(),
            last,
            next,
            acknowledged.is_some_and(|a| ids.contains_key(a)),
        )
        .and_then(|n| renamed(n, &ids)),
        _ => None,
    };

    let mut context: Map<String, Value> = KEPT
        .iter()
        .filter_map(|k| Some(((*k).to_owned(), s.context.get(*k)?.clone())))
        .collect();
    if let Some(c) = checkpoint {
        context.insert("checkpoint".into(), c);
    }
    // The branch is a conversation of its own (generation "") on the same model.
    if let Some(lane) = super::compose::kept_lane(&s.context) {
        context.insert(
            super::compose::MODEL_LANE.into(),
            json!({"generation": "", "lane": lane}),
        );
    }

    let title: Option<String> =
        sqlx::query_scalar("SELECT title FROM sessions WHERE id = $1::uuid")
            .bind(session_id)
            .fetch_one(&mut *tx)
            .await?;
    let turns = i64::try_from(copied.iter().filter(|r| r.2).count()).unwrap_or(i64::MAX);
    let branch: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, title, context,
                               native_conversation, message_count, protection_level, flow_label)
         SELECT user_id, workspace_id, 'webchat', 'branch-' || gen_random_uuid(), $2, $3::jsonb,
                $4::jsonb, $5::int4, greatest(protection_level, $6::int2), flow_label
           FROM sessions WHERE id = $1::uuid AND kind = 'chat' AND group_channel_id IS NULL
         RETURNING id::text",
    )
    .bind(session_id)
    .bind(branch_title(title))
    .bind(Value::Object(context).to_string())
    .bind(snapshot.map(|n| n.to_string()))
    .bind(turns)
    .bind(raised_level)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(BranchError::Refused(NOT_YOURS_ALONE))?;

    // The copied messages were answered with the instructions the original
    // began with, or without any. One that has not read them yet leaves the
    // branch to read the current ones, as it does itself.
    sqlx::query(
        "INSERT INTO session_instructions (session_id, generation, instructions)
         SELECT $2::uuid, '', text FROM (
           SELECT coalesce((SELECT instructions FROM session_instructions
                             WHERE session_id = $1::uuid AND generation = $3),
                           CASE WHEN $4 THEN '' END) AS text) AS kept
          WHERE text IS NOT NULL",
    )
    .bind(session_id)
    .bind(&branch)
    .bind(&generation)
    .bind(began_without_instructions(&s.context, &generation))
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content, tool_calls, tool_call_id, tool_name,
                               agent_id, metadata, created_at, author_user_id)
         SELECT i.new, $2::uuid, m.role, m.content, m.tool_calls, m.tool_call_id, m.tool_name,
                m.agent_id, m.metadata - 'sessionGeneration' - 'skillNudge', m.created_at, m.author_user_id
           FROM unnest($3::text[]::uuid[], $4::text[]::uuid[]) AS i(old, new)
           JOIN messages m ON m.id = i.old AND m.session_id = $1::uuid",
    )
    .bind(session_id)
    .bind(&branch)
    .bind(&old)
    .bind(&new)
    .execute(&mut *tx)
    .await?;
    copy_blocks(&mut tx, session_id, &branch).await?;
    tx.commit().await?;
    Ok(branch)
}

/// Copies the interactive answers the branch's messages show. A block is read
/// through its own session only, so each copy gets an id, which takes the
/// place of the original's in the messages and the snapshot.
async fn copy_blocks(
    conn: &mut sqlx::PgConnection,
    session_id: &str,
    branch: &str,
) -> Result<(), sqlx::Error> {
    let blocks = sqlx::query(
        "SELECT b.id::text, gen_random_uuid()::text FROM inline_ui_blocks b
          WHERE b.session_id = $1::uuid
            AND EXISTS (SELECT 1 FROM messages m WHERE m.session_id = $2::uuid
                         AND strpos(m.content, '[[octi-ui:' || b.id) > 0)",
    )
    .bind(session_id)
    .bind(branch)
    .fetch_all(&mut *conn)
    .await?;
    for block in blocks {
        let (old, new): (String, String) = (block.get(0), block.get(1));
        sqlx::query(
            "INSERT INTO inline_ui_blocks (id, session_id, run_id, agent_id, requester_id, title, height_hint,
                    css, html, js, scripts, tainted, risk, issues, created_at, kind, view, state)
             SELECT $2::uuid, $3::uuid, run_id, agent_id, requester_id, title, height_hint,
                    css, html, js, scripts, tainted, risk, issues, created_at, kind, view, state
               FROM inline_ui_blocks WHERE id = $1::uuid",
        )
        .bind(&old)
        .bind(&new)
        .bind(branch)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE messages SET content = replace(content, $2, $3),
                    metadata = replace(metadata::text, $2, $3)::jsonb
              WHERE session_id = $1::uuid
                AND (strpos(content, $2) > 0 OR strpos(metadata::text, $2) > 0)",
        )
        .bind(branch)
        .bind(&old)
        .bind(&new)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE sessions SET native_conversation = replace(native_conversation::text, $2, $3)::jsonb
              WHERE id = $1::uuid AND strpos(native_conversation::text, $2) > 0",
        )
        .bind(branch)
        .bind(&old)
        .bind(&new)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
