//! A message sent in place of an earlier one (`chat.send` with `replaces`):
//! that message and everything after it leave the chat, and what the session
//! kept of them for its next turn is put back to before it.
//!
//! Nothing is deleted. The rows are marked `visibility: internal`, which every
//! reader of a conversation already skips, and `replacedAt`. What those turns
//! did outside the chat (files, sent mail, memories) stays done.

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use super::store::{MessageCursor, generation_of};
use crate::session_compaction::{checkpoint_of, native_messages, through_of};

const NOT_FOUND: &str =
    "The message to replace is no longer in this chat. Reload the chat and try again.";
const NOT_THE_USERS: &str = "Only a message you wrote can be replaced.";
const CLEARED: &str = "The message to replace is from before this conversation was cleared.";

/// What replacing a message left.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Replaced {
    /// The files the replaced message carried (their workspace paths).
    pub files: Vec<String>,
    /// The session's protection level, which covers those files.
    pub protection_level: Option<i64>,
}

/// The conversation's rows a turn reads, as `messages m` of the session `$1`
/// in generation `$2`, cleared at `$3`.
pub(super) const IN_CONVERSATION: &str =
    "coalesce(m.metadata->>'visibility', 'visible') <> 'internal'
    AND (m.metadata->>'sessionGeneration' = $2
         OR (m.metadata->>'sessionGeneration' IS NULL
             AND ($3::text IS NULL OR m.created_at > $3::timestamptz)))";

pub(super) struct Session {
    pub(super) context: Value,
    pub(super) native: Option<Value>,
    protection_level: Option<i64>,
}

impl Session {
    pub(super) fn cleared_at(&self) -> Option<&str> {
        self.context
            .get("clearedAt")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
    }
}

fn db(e: &sqlx::Error) -> String {
    e.to_string()
}

pub(super) async fn session(
    conn: &mut PgConnection,
    id: &str,
    lock: bool,
) -> Result<Session, String> {
    let sql = format!(
        "SELECT coalesce(context, '{{}}'::jsonb)::text, native_conversation::text, protection_level::int8
           FROM sessions WHERE id = $1::uuid{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|e| db(&e))?
        .ok_or(NOT_FOUND)?;
    let context: String = row.get(0);
    let native: Option<String> = row.get(1);
    Ok(Session {
        context: serde_json::from_str(&context).map_err(|e| e.to_string())?,
        native: native
            .map(|n| serde_json::from_str(&n).map_err(|e| e.to_string()))
            .transpose()?,
        protection_level: row.get(2),
    })
}

/// The stored files of the message, when it may be replaced.
async fn target(
    conn: &mut PgConnection,
    session_id: &str,
    s: &Session,
    message_id: &str,
) -> Result<Vec<String>, String> {
    if uuid::Uuid::parse_str(message_id).is_err() {
        return Err(NOT_FOUND.into());
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT m.role::text, coalesce(m.metadata, '{{}}'::jsonb)::text, ({IN_CONVERSATION})
           FROM messages m
          WHERE m.session_id = $1::uuid AND m.id = $4::uuid
            AND coalesce(m.metadata->>'visibility', 'visible') <> 'internal'"
    )))
    .bind(session_id)
    .bind(generation_of(&s.context))
    .bind(s.cleared_at())
    .bind(message_id)
    .fetch_optional(conn)
    .await
    .map_err(|e| db(&e))?
    .ok_or(NOT_FOUND)?;
    let metadata: Value =
        serde_json::from_str(&row.get::<String, _>(1)).map_err(|e| e.to_string())?;
    let by_user = row.get::<String, _>(0) == "user"
        && metadata
            .get("trigger")
            .and_then(Value::as_str)
            .is_none_or(|t| t == "user");
    if !by_user {
        return Err(NOT_THE_USERS.into());
    }
    if !row.get::<Option<bool>, _>(2).unwrap_or(false) {
        return Err(CLEARED.into());
    }
    Ok(metadata
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a["source"] == "user")
        .filter_map(|a| a["path"].as_str().map(str::to_owned))
        .collect())
}

/// Is `row` of the session before the message `target`? A row that is gone is
/// not known to be.
async fn before(
    conn: &mut PgConnection,
    session_id: &str,
    row: Option<&str>,
    target: &str,
) -> Result<bool, String> {
    let Some(row) = row.filter(|r| uuid::Uuid::parse_str(r).is_ok()) else {
        return Ok(false);
    };
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM messages r, messages t
                         WHERE r.session_id = $1::uuid AND r.id = $2::uuid
                           AND t.session_id = $1::uuid AND t.id = $3::uuid
                           AND (r.created_at, r.id) < (t.created_at, t.id))",
    )
    .bind(session_id)
    .bind(row)
    .bind(target)
    .fetch_one(conn)
    .await
    .map_err(|e| db(&e))
}

/// The native snapshot up to the replaced message, acknowledged up to the row
/// before it. `None` when it does not hold that point: the next turn then
/// reads the stored rows.
pub(super) fn cut_snapshot(
    mut snapshot: Value,
    message_id: &str,
    previous: Option<&MessageCursor>,
) -> Option<Value> {
    let at = native_messages(&snapshot)
        .iter()
        .position(|m| m["sourceMessageId"] == message_id)
        .filter(|at| *at > 0)?;
    let previous = previous?;
    snapshot["messages"].as_array_mut()?.truncate(at);
    snapshot["acknowledged"] = json!({"id": previous.id, "createdAt": previous.created_at});
    Some(snapshot)
}

/// May `message_id` be replaced? The reason why not is for the user.
pub(super) async fn check(pool: &PgPool, session_id: &str, message_id: &str) -> Result<(), String> {
    let mut conn = pool.acquire().await.map_err(|e| db(&e))?;
    let s = session(&mut conn, session_id, false).await?;
    target(&mut conn, session_id, &s, message_id)
        .await
        .map(drop)
}

/// Takes `message_id` and everything after it out of the conversation.
pub(super) async fn replace(
    pool: &PgPool,
    session_id: &str,
    message_id: &str,
) -> Result<Replaced, String> {
    let mut tx = pool.begin().await.map_err(|e| db(&e))?;
    let s = session(&mut tx, session_id, true).await?;
    let files = target(&mut tx, session_id, &s, message_id).await?;
    let generation = generation_of(&s.context);

    // A summary that covers the message holds what is replaced: without it
    // the next turn reads the rows again (and may summarize them anew).
    let checkpoint = checkpoint_of(&s.context, &generation);
    let through = checkpoint.and_then(through_of).map(|t| t.0);
    let keep_checkpoint = before(&mut tx, session_id, through, message_id).await?;

    let entry = checkpoint.and_then(|c| c.get("entryId"));
    let snapshot = s
        .native
        .filter(|n| n["generation"] == generation.as_str() && n.get("checkpointId") == entry)
        .filter(|_| keep_checkpoint || checkpoint.is_none());
    let snapshot = match snapshot {
        None => None,
        Some(n) => {
            let acknowledged = n.pointer("/acknowledged/id").and_then(Value::as_str);
            if before(&mut tx, session_id, acknowledged, message_id).await? {
                Some(n)
            } else {
                let previous: Option<(String, String)> =
                    sqlx::query_as(sqlx::AssertSqlSafe(format!(
                        "SELECT m.id::text, to_char(m.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
                           FROM messages m, messages t
                          WHERE m.session_id = $1::uuid AND m.role IN ('user', 'assistant')
                            AND {IN_CONVERSATION}
                            AND t.id = $4::uuid
                            AND (m.created_at, m.id) < (t.created_at, t.id)
                          ORDER BY m.created_at DESC, m.id DESC LIMIT 1"
                    )))
                    .bind(session_id)
                    .bind(&generation)
                    .bind(s.context.get("clearedAt").and_then(Value::as_str).filter(|c| !c.is_empty()))
                    .bind(message_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| db(&e))?;
                let previous = previous
                    .map(|(id, created_at)| MessageCursor { id, created_at })
                    // The row the summary ends with is not read after it.
                    .filter(|p| through != Some(p.id.as_str()));
                cut_snapshot(n, message_id, previous.as_ref())
            }
        }
    };

    sqlx::query(
        "UPDATE messages m
            SET metadata = coalesce(m.metadata, '{}'::jsonb)
                || jsonb_build_object('visibility', 'internal', 'replacedAt', to_jsonb(now()))
           FROM messages t
          WHERE t.id = $2::uuid AND m.session_id = $1::uuid
            AND (m.created_at, m.id) >= (t.created_at, t.id)
            AND coalesce(m.metadata->>'visibility', 'visible') <> 'internal'",
    )
    .bind(session_id)
    .bind(message_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| db(&e))?;

    // As `/clear`, but for the conversation's generation, tool groups and
    // static prompt, which the kept part still has. A CLI model's own
    // conversation cannot be cut: it starts a new one from the kept rows.
    let mut gone = vec![
        "compactionState",
        "cliSessions",
        "nativeConversation",
        "activeCommand",
        "planningState",
    ];
    if !keep_checkpoint {
        gone.extend(["checkpoint", "compactedSummary"]);
    }
    sqlx::query(
        "UPDATE sessions SET context = coalesce(context, '{}'::jsonb) - $2::text[],
                native_conversation = $3::jsonb, updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(session_id)
    .bind(gone)
    .bind(snapshot.map(|n| n.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(|e| db(&e))?;
    tx.commit().await.map_err(|e| db(&e))?;
    Ok(Replaced {
        files,
        protection_level: s.protection_level,
    })
}

/// The files of the new message: one the replaced message already had needs
/// no new classification, the session's level already covers it.
pub(super) fn classified(files: &[Value], replaced: &Replaced) -> Vec<Value> {
    files
        .iter()
        .map(|f| {
            let mut f = f.clone();
            let had = f["path"]
                .as_str()
                .is_some_and(|p| replaced.files.iter().any(|r| r == p));
            if had
                && f.get("protectionLevel").is_none()
                && let Some(level) = replaced.protection_level.filter(|l| (1..=4).contains(l))
            {
                f["protectionLevel"] = json!(level);
            }
            f
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Value {
        json!({"generation": "", "acknowledged": {"id": "a2", "createdAt": "z"}, "messages": [
            {"role": "user", "content": "one", "sourceMessageId": "u1"},
            {"role": "assistant", "content": "", "toolCalls": [{"id": "c"}]},
            {"role": "tool", "content": "r", "toolCallId": "c"},
            {"role": "assistant", "content": "first"},
            {"role": "user", "content": "two", "sourceMessageId": "u2"},
            {"role": "assistant", "content": "second"},
        ]})
    }

    #[test]
    fn a_snapshot_is_cut_before_the_replaced_message() {
        let row = MessageCursor {
            id: "a1".into(),
            created_at: "y".into(),
        };
        let cut = cut_snapshot(snapshot(), "u2", Some(&row)).unwrap();
        assert_eq!(cut["messages"].as_array().unwrap().len(), 4);
        assert_eq!(cut["acknowledged"], json!({"id": "a1", "createdAt": "y"}));
        // The first message, one it does not hold, or no row left to
        // acknowledge: nothing to continue from.
        assert_eq!(cut_snapshot(snapshot(), "u1", Some(&row)), None);
        assert_eq!(cut_snapshot(snapshot(), "u9", Some(&row)), None);
        assert_eq!(cut_snapshot(snapshot(), "u2", None), None);
    }

    #[test]
    fn a_kept_file_keeps_its_classification() {
        let replaced = Replaced {
            files: vec!["a.txt".into()],
            protection_level: Some(3),
        };
        let files = [
            json!({"path": "a.txt"}),
            json!({"path": "a.txt", "protectionLevel": 4}),
            json!({"path": "new.txt"}),
        ];
        assert_eq!(
            classified(&files, &replaced),
            [
                json!({"path": "a.txt", "protectionLevel": 3}),
                json!({"path": "a.txt", "protectionLevel": 4}),
                json!({"path": "new.txt"}),
            ]
        );
    }
}
