//! Group-channel enrolments at runtime (src/channels/group-channels.ts and the
//! thread / access / budget parts of group-bridge.ts): the cached lookup the
//! adapters hit for every group message, `join` / `leave` from inside the
//! chat, the Telegram chat-id move, ✅ / ❌ feedback, the unprompted-post
//! slot, and the member's thread session (or the bound space's room).
//!
//! The REST handlers in `channels.rs` write the same rows; they call
//! [`invalidate`] / [`forget_threads`] so a change there is seen here at once.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use super::{MAIN_THREAD, group_audit, group_json, unbind_in_tx};
use crate::pipeline::workspace::is_uuid;
use crate::routes::spaces::{self, Read, Refusal, can};

/// A `group_channels` row (`GroupChannel`), as [`group_json`] renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupChannel {
    pub(crate) id: String,
    pub(crate) channel_type: String,
    pub(crate) channel_id: String,
    pub(crate) label: Option<String>,
    pub(crate) owner_user_id: String,
    pub(crate) mode: String,
    pub(crate) quiet_hours_start: Option<i32>,
    pub(crate) quiet_hours_end: Option<i32>,
    pub(crate) timezone: String,
    pub(crate) max_unprompted_per_day: i32,
    pub(crate) min_minutes_between: i32,
    pub(crate) last_unprompted_at: Option<String>,
    pub(crate) unprompted_day: Option<String>,
    pub(crate) unprompted_count: i32,
    pub(crate) workspace_id: Option<String>,
    /// Messages posted in a thread while a turn runs there reach the turn
    /// as context (steering S11).
    #[serde(default = "listen_in_default")]
    pub(crate) listen_in: bool,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
}

const fn listen_in_default() -> bool {
    true
}

impl GroupChannel {
    fn parse(text: &str) -> Result<Self, sqlx::Error> {
        serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
    }
    pub(crate) fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

type Res<T> = Result<T, sqlx::Error>;

fn refusal(r: Refusal) -> sqlx::Error {
    match r {
        Refusal::Fail(f) => sqlx::Error::Protocol(format!("{f:?}")),
        Refusal::Space(code, msg) => sqlx::Error::Protocol(format!("{code}: {msg}")),
        Refusal::Reply(_) => sqlx::Error::Protocol("refused".into()),
    }
}

// ── Lookup (hot path) ────────────────────────────────────────────────────

const CACHE_TTL: Duration = Duration::from_secs(30);
const THREAD_ACTIVE_TTL: Duration = Duration::from_mins(10);
const MAX_THREAD_KEYS: usize = 10_000;

type Cache = HashMap<String, (Option<GroupChannel>, Instant)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);
/// `groupId:threadId` → (active, when).
static THREADS: LazyLock<Mutex<HashMap<String, (bool, Instant)>>> = LazyLock::new(Mutex::default);

fn key(kind: &str, chat: &str) -> String {
    format!("{kind}:{chat}")
}

/// After a write: forget this chat's enrolment lookup.
pub(crate) fn invalidate(kind: &str, chat: &str) {
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key(kind, chat));
}

/// After a removal or (un)binding: the group's threads are re-checked.
pub(crate) fn forget_threads(group_id: &str) {
    let prefix = format!("{group_id}:");
    THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|k, _| !k.starts_with(&prefix));
}

/// `invalidateGroupChannel`: the chat's enrolment and its threads.
pub(crate) fn invalidate_group(kind: &str, chat: &str, group_id: &str) {
    invalidate(kind, chat);
    forget_threads(group_id);
}

/// `forgetGroupThread`: a member deleted their thread session.
pub(crate) fn forget_thread(group_id: &str, thread: &str) {
    THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&format!("{group_id}:{thread}"));
}

fn remember_thread(k: String, active: bool) {
    let mut t = THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    t.insert(k, (active, Instant::now()));
    if t.len() > MAX_THREAD_KEYS
        && let Some(oldest) = t
            .iter()
            .min_by_key(|(_, (_, at))| *at)
            .map(|(k, _)| k.clone())
    {
        // ponytail: O(n) scan on overflow only; an LRU list if this ever shows.
        t.remove(&oldest);
    }
}

async fn fetch_where(
    db: &PgPool,
    cond: &str,
    a: &str,
    b: Option<&str>,
) -> Res<Option<GroupChannel>> {
    let q = format!(
        "SELECT {} FROM group_channels g WHERE {cond} LIMIT 1",
        group_json()
    );
    let mut query = sqlx::query_scalar::<_, String>(AssertSqlSafe(q)).bind(a);
    if let Some(b) = b {
        query = query.bind(b);
    }
    query
        .fetch_optional(db)
        .await?
        .map(|t| GroupChannel::parse(&t))
        .transpose()
}

/// `findGroupChannel`: cached 30 s; writes here invalidate it.
pub(crate) async fn find(db: &PgPool, kind: &str, chat: &str) -> Res<Option<GroupChannel>> {
    let k = key(kind, chat);
    if let Some((row, at)) = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&k)
        && at.elapsed() < CACHE_TTL
    {
        return Ok(row.clone());
    }
    let row = fetch_where(
        db,
        "g.channel_type = $1 AND g.channel_id = $2",
        kind,
        Some(chat),
    )
    .await?;
    CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(k, (row.clone(), Instant::now()));
    Ok(row)
}

/// `isGroupChannelActive`: paused while the owner is deactivated. Not cached.
pub(crate) async fn is_active(db: &PgPool, group: &GroupChannel) -> Res<bool> {
    let active: Option<bool> =
        sqlx::query_scalar("SELECT is_active FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(&group.owner_user_id)
            .fetch_optional(db)
            .await?;
    Ok(active == Some(true))
}

// ── Enrolment from inside the channel ────────────────────────────────────

/// `JoinResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Join {
    Enrolled(GroupChannel),
    TookOver(GroupChannel, String),
    AlreadyYours(GroupChannel),
    Taken(String),
}

async fn owner_summary(db: &PgPool, user: &str) -> Res<(String, bool)> {
    let row: Option<(String, bool)> =
        sqlx::query_as("SELECT username, is_active FROM users WHERE id = $1::uuid LIMIT 1")
            .bind(user)
            .fetch_optional(db)
            .await?;
    Ok(row.unwrap_or_else(|| ("a deleted user".into(), false)))
}

/// `joinGroupChannel`: enrol the chat, or take it over from a deactivated
/// owner. The caller established that `user` posted in the chat.
pub(crate) async fn join(
    db: &PgPool,
    kind: &str,
    chat: &str,
    label: Option<&str>,
    user: &str,
) -> Res<Join> {
    // A lost race retries; three rounds settle any real contention.
    for _ in 0..3 {
        invalidate(kind, chat);
        if let Some(existing) = find(db, kind, chat).await? {
            if existing.owner_user_id == user {
                return Ok(Join::AlreadyYours(existing));
            }
            let (owner, active) = owner_summary(db, &existing.owner_user_id).await?;
            if active {
                return Ok(Join::Taken(owner));
            }
            let mut tx = db.begin().await?;
            // Guard on the previous owner: of two members taking over at once only one wins.
            // The new owner pays for unprompted posts, so back to mention mode.
            let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "UPDATE group_channels g SET owner_user_id = $2::uuid, mode = 'mention', updated_at = now()
                 WHERE g.id = $1::uuid AND g.owner_user_id = $3::uuid RETURNING {}",
                group_json()
            )))
            .bind(&existing.id)
            .bind(user)
            .bind(&existing.owner_user_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(mut updated) = row.map(|t| GroupChannel::parse(&t)).transpose()? else {
                drop(tx);
                continue;
            };
            // A binding to a space was the previous owner's (§9.4): it ends here.
            if updated.workspace_id.is_some() {
                unbind_in_tx(&mut tx, &updated.to_value(), user, "owner_changed")
                    .await
                    .map_err(refusal)?;
                updated.workspace_id = None;
            }
            tx.commit().await?;
            invalidate_group(kind, chat, &updated.id);
            group_audit(
                db,
                user,
                &updated.to_value(),
                json!({ "takenOverFrom": existing.owner_user_id }),
            )
            .await;
            // The channel's spend budget is filed under its owner, who is notified.
            if let Err(err) = sqlx::query(
                "UPDATE spend_budgets SET user_id = $2::uuid, updated_at = now()
                 WHERE scope_kind = 'group_channel' AND scope_ref = $1",
            )
            .bind(&updated.id)
            .bind(user)
            .execute(db)
            .await
            {
                tracing::error!(%err, group_channel_id = %updated.id, "Could not move the channel's spend budget to its new owner");
            }
            return Ok(Join::TookOver(updated, owner));
        }
        let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO group_channels AS g (channel_type, channel_id, label, owner_user_id)
             VALUES ($1, $2, $3, $4::uuid) ON CONFLICT DO NOTHING RETURNING {}",
            group_json()
        )))
        .bind(kind)
        .bind(chat)
        .bind(label)
        .bind(user)
        .fetch_optional(db)
        .await?;
        invalidate(kind, chat);
        // Lost a race with another member's join: report whoever won.
        let Some(created) = row.map(|t| GroupChannel::parse(&t)).transpose()? else {
            continue;
        };
        group_audit(db, user, &created.to_value(), json!({ "enrolled": true })).await;
        return Ok(Join::Enrolled(created));
    }
    Err(sqlx::Error::Protocol(
        "group channel join kept racing".into(),
    ))
}

/// `LeaveResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leave {
    Left,
    NotEnrolled,
    NotOwner,
}

/// `leaveGroupChannel`: the owner (or an admin) removes the enrolment.
pub(crate) async fn leave(
    db: &PgPool,
    kind: &str,
    chat: &str,
    user: &str,
    admin: bool,
) -> Res<Leave> {
    invalidate(kind, chat);
    let Some(existing) = find(db, kind, chat).await? else {
        return Ok(Leave::NotEnrolled);
    };
    if existing.owner_user_id != user && !admin {
        return Ok(Leave::NotOwner);
    }
    remove(db, &existing.id, user, admin).await?;
    Ok(Leave::Left)
}

/// `removeGroupChannel`: the owner's own, or any for an admin. `None` when
/// not found / not allowed.
pub(crate) async fn remove(
    db: &PgPool,
    id: &str,
    user: &str,
    admin: bool,
) -> Res<Option<GroupChannel>> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let mut tx = db.begin().await?;
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM group_channels g
         WHERE g.id = $1::uuid AND ($3::boolean OR g.owner_user_id::text = $2) FOR UPDATE LIMIT 1",
        group_json()
    )))
    .bind(id)
    .bind(user)
    .bind(admin)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(group) = row.map(|t| GroupChannel::parse(&t)).transpose()? else {
        return Ok(None);
    };
    // A bound channel's space records that its binding ended (I10).
    unbind_in_tx(&mut tx, &group.to_value(), user, "channel_removed")
        .await
        .map_err(refusal)?;
    sqlx::query("DELETE FROM group_channels WHERE id = $1::uuid")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    invalidate_group(&group.channel_type, &group.channel_id, &group.id);
    // The budget names the enrolment, not a foreign key.
    if let Err(err) = sqlx::query(
        "DELETE FROM spend_budgets WHERE scope_kind = 'group_channel' AND scope_ref = $1",
    )
    .bind(id)
    .execute(db)
    .await
    {
        tracing::error!(%err, group_channel_id = id, "Could not delete the removed channel's spend budget");
    }
    let by_admin = admin && group.owner_user_id != user;
    group_audit(
        db,
        user,
        &group.to_value(),
        json!({ "deleted": true, "byAdmin": by_admin }),
    )
    .await;
    Ok(Some(group))
}

/// End current bindings for a member who lost ownership of the space.
pub(crate) async fn end_bindings_of_former_owner(
    db: &PgPool,
    workspace: &str,
    user: &str,
) -> Res<()> {
    let mut tx = db.begin().await?;
    let groups: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM group_channels g
         WHERE g.workspace_id = $1::uuid AND g.owner_user_id = $2::uuid ORDER BY g.id FOR UPDATE",
        group_json()
    )))
    .bind(workspace)
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    if groups.is_empty() {
        return Ok(());
    }
    let still_owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM workspace_members
          WHERE workspace_id = $1::uuid AND user_id = $2::uuid AND role = 'owner')",
    )
    .bind(workspace)
    .bind(user)
    .fetch_one(&mut *tx)
    .await?;
    if still_owner {
        return Ok(());
    }
    let groups = groups
        .iter()
        .map(|row| GroupChannel::parse(row))
        .collect::<Result<Vec<_>, _>>()?;
    for group in &groups {
        unbind_in_tx(&mut tx, &group.to_value(), user, "owner_left")
            .await
            .map_err(refusal)?;
    }
    tx.commit().await?;
    for group in groups {
        invalidate_group(&group.channel_type, &group.channel_id, &group.id);
    }
    Ok(())
}

/// `moveGroupChannel`: the platform gave the chat a new id (a Telegram group
/// upgraded to a supergroup). The enrolment and the chat's sessions move.
pub(crate) async fn move_chat(db: &PgPool, kind: &str, from: &str, to: &str) -> Res<bool> {
    let mut tx = db.begin().await?;
    let moved = sqlx::query(
        "UPDATE group_channels SET channel_id = $3, updated_at = now() WHERE channel_type = $1 AND channel_id = $2",
    )
    .bind(kind)
    .bind(from)
    .bind(to)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if moved {
        sqlx::query(
            "UPDATE sessions SET channel_id = $3 WHERE channel_type = $1 AND channel_id = $2",
        )
        .bind(kind)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    invalidate(kind, from);
    invalidate(kind, to);
    if moved {
        tracing::info!(kind, from, to, "Group channel moved to a new chat id");
    }
    Ok(moved)
}

// ── Feedback and unprompted posts ────────────────────────────────────────

/// `recordGroupFeedback` / `removeGroupFeedback`: a member's ✅ (1) or ❌ (-1)
/// on one of the bot's messages; a second reaction replaces the first, and
/// taking one back removes only the matching value.
pub(crate) async fn feedback(
    db: &PgPool,
    group: &str,
    message: &str,
    thread: Option<&str>,
    user: &str,
    value: i16,
    removed: bool,
) -> Res<()> {
    if removed {
        sqlx::query(
            "DELETE FROM group_channel_feedback WHERE group_channel_id = $1::uuid AND message_id = $2
               AND user_id = $3::uuid AND value = $4",
        )
        .bind(group)
        .bind(message)
        .bind(user)
        .bind(value)
        .execute(db)
        .await?;
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO group_channel_feedback (group_channel_id, message_id, thread_id, user_id, value)
         VALUES ($1::uuid, $2, $3, $4::uuid, $5)
         ON CONFLICT (group_channel_id, message_id, user_id) DO UPDATE SET value = EXCLUDED.value, created_at = now()",
    )
    .bind(group)
    .bind(message)
    .bind(thread)
    .bind(user)
    .bind(value)
    .execute(db)
    .await?;
    Ok(())
}

/// `recentGroupFeedback`: ✅ / ❌ since `since` (ISO), what slows listen.
pub(crate) async fn recent_feedback(db: &PgPool, group: &str, since: &str) -> Res<(i64, i64)> {
    sqlx::query_as(
        "SELECT count(*) FILTER (WHERE value = 1), count(*) FILTER (WHERE value = -1)
         FROM group_channel_feedback WHERE group_channel_id = $1::uuid AND created_at >= $2::timestamptz",
    )
    .bind(group)
    .bind(since)
    .fetch_one(db)
    .await
}

/// `listUnpromptedGroupChannels`: enrolments that may post unprompted.
pub(crate) async fn list_unprompted(db: &PgPool) -> Res<Vec<GroupChannel>> {
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM group_channels g WHERE g.mode <> 'mention'",
        group_json()
    )))
    .fetch_all(db)
    .await?;
    rows.iter().map(|t| GroupChannel::parse(t)).collect()
}

/// `claimUnpromptedSlot`: one conditional UPDATE, so of two processes only
/// one wins. `day` is the channel-local `YYYY-MM-DD`.
pub(crate) async fn claim_unprompted_slot(
    db: &PgPool,
    group: &GroupChannel,
    day: &str,
) -> Res<bool> {
    let claimed = sqlx::query(
        "UPDATE group_channels SET last_unprompted_at = now(), unprompted_day = $2,
           unprompted_count = CASE WHEN unprompted_day = $2 THEN unprompted_count + 1 ELSE 1 END
         WHERE id = $1::uuid AND mode <> 'mention'
           AND (last_unprompted_at IS NULL OR last_unprompted_at <= now() - make_interval(mins => min_minutes_between))
           AND (unprompted_day IS DISTINCT FROM $2 OR unprompted_count < max_unprompted_per_day)",
    )
    .bind(&group.id)
    .bind(day)
    .execute(db)
    .await?
    .rows_affected();
    Ok(claimed > 0)
}

// ── Threads, sessions, rooms ─────────────────────────────────────────────

/// `bridgedRoomOf`: the thread's room in the space the channel is bound to now.
pub(crate) async fn bridged_room_of(
    c: &mut PgConnection,
    group: &str,
    thread: &str,
) -> Res<Option<String>> {
    if !is_uuid(group) {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT r.session_id::text FROM group_channel_rooms r
         JOIN group_channels g ON g.id = r.group_channel_id
         JOIN sessions s ON s.id = r.session_id
         WHERE r.group_channel_id = $1::uuid AND r.thread_id = $2 AND s.workspace_id = g.workspace_id
         LIMIT 1",
    )
    .bind(group)
    .bind(thread)
    .fetch_optional(c)
    .await
}

/// `SpaceError` and friends as one line of text.
pub(crate) fn refusal_text(r: Refusal) -> String {
    match r {
        Refusal::Space(_, message) => message,
        Refusal::Reply(reply) => reply
            .body()
            .get("error")
            .and_then(Value::as_str)
            .map_or_else(|| reply.body().to_string(), str::to_owned),
        Refusal::Fail(f) => format!("{f:?}"),
    }
}

/// `resolveBridgedRoom`: the thread's room in the space the channel is bound
/// to, created (open, by the channel's owner, audited) on the thread's first
/// message. `title` names a thread's room after its first words.
pub(crate) async fn resolve_bridged_room(
    db: &PgPool,
    group: &GroupChannel,
    thread: &str,
    title: Option<&str>,
) -> Result<String, String> {
    let ws = group
        .workspace_id
        .as_deref()
        .ok_or("resolveBridgedRoom: the channel is not bound to a space")?;
    let e = |e: sqlx::Error| e.to_string();
    let mut c = db.acquire().await.map_err(e)?;
    if let Some(room) = bridged_room_of(&mut c, &group.id, thread)
        .await
        .map_err(e)?
    {
        return Ok(room);
    }
    let place = group.label.as_deref().unwrap_or(&group.channel_id);
    let room_title: String = match title.filter(|t| !t.is_empty() && thread != MAIN_THREAD) {
        Some(t) => format!("{place} · {t}"),
        None => place.to_owned(),
    }
    .chars()
    .take(120)
    .collect();
    let mut tx = db.begin().await.map_err(e)?;
    // Held to the commit: an unbinding (which locks the row for update) waits.
    let current: Option<Option<String>> = sqlx::query_scalar(
        "SELECT workspace_id::text FROM group_channels WHERE id = $1::uuid FOR SHARE",
    )
    .bind(&group.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(e)?;
    if current.flatten().as_deref() != Some(ws) {
        return Err("This channel is no longer bound to that space".into());
    }
    // A mapping of the thread to a room of another space is a leftover: it goes.
    sqlx::query(
        "DELETE FROM group_channel_rooms r WHERE r.group_channel_id = $1::uuid AND r.thread_id = $2
           AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = r.session_id AND s.workspace_id = $3::uuid)",
    )
    .bind(&group.id)
    .bind(thread)
    .bind(ws)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    let room = crate::routes::rooms::create_room_in_tx(
        &mut tx,
        ws,
        &group.owner_user_id,
        &room_title,
        "space",
        &[],
    )
    .await
    .map_err(refusal_text)?;
    let mapped: Option<String> = sqlx::query_scalar(
        "INSERT INTO group_channel_rooms (group_channel_id, thread_id, session_id)
         VALUES ($1::uuid, $2, $3::uuid) ON CONFLICT DO NOTHING RETURNING session_id::text",
    )
    .bind(&group.id)
    .bind(thread)
    .bind(&room)
    .fetch_optional(&mut *tx)
    .await
    .map_err(e)?;
    if mapped.is_none() {
        // Another message of the thread created its room first: drop ours.
        drop(tx);
        return bridged_room_of(&mut c, &group.id, thread)
            .await
            .map_err(e)?
            .ok_or_else(|| "resolveBridgedRoom: the thread's room vanished".to_owned());
    }
    spaces::audit(
        &mut tx,
        &group.owner_user_id,
        "space_content_changed",
        ws,
        Some(("room", &room)),
        json!({ "created": true, "title": room_title, "visibility": "space",
            "groupChannelId": group.id, "threadId": thread }),
    )
    .await
    .map_err(refusal_text)?;
    tx.commit().await.map_err(e)?;
    forget_thread(&group.id, thread);
    Ok(room)
}

/// `isGroupThreadActive`: some member talked to the bot in this thread (or,
/// bound, it has a room). "No" is cached 30 s, "yes" 10 min.
pub(crate) async fn is_thread_active(db: &PgPool, group: &str, thread: &str) -> Res<bool> {
    let k = format!("{group}:{thread}");
    if let Some((active, at)) = THREADS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&k)
        .copied()
        && at.elapsed() < if active { THREAD_ACTIVE_TTL } else { CACHE_TTL }
    {
        return Ok(active);
    }
    let has: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sessions WHERE group_channel_id = $1::uuid AND thread_id = $2)",
    )
    .bind(group)
    .bind(thread)
    .fetch_one(db)
    .await?;
    let active = has
        || bridged_room_of(&mut *db.acquire().await?, group, thread)
            .await?
            .is_some();
    remember_thread(k, active);
    Ok(active)
}

/// `resolveBridgedRoom`: the thread's room, created on first use by the
/// channel's owner. A channel unbound since refuses.
async fn resolve_room(
    db: &PgPool,
    group: &GroupChannel,
    ws: &str,
    thread: &str,
    title: Option<&str>,
) -> Res<String> {
    if let Some(room) = bridged_room_of(&mut *db.acquire().await?, &group.id, thread).await? {
        return Ok(room);
    }
    let place = group.label.as_deref().unwrap_or(&group.channel_id);
    let full = match title {
        Some(t) if thread != MAIN_THREAD && !t.is_empty() => format!("{place} · {t}"),
        _ => place.to_owned(),
    };
    // `.slice(0, 120)` in UTF-16 units.
    let units: Vec<u16> = full.encode_utf16().take(120).collect();
    let room_title = String::from_utf16_lossy(&units);
    let mut tx = db.begin().await?;
    // Held to the commit: an unbinding (which locks the row for update) waits.
    let current: Option<Option<String>> = sqlx::query_scalar(
        "SELECT workspace_id::text FROM group_channels WHERE id = $1::uuid FOR SHARE LIMIT 1",
    )
    .bind(&group.id)
    .fetch_optional(&mut *tx)
    .await?;
    if current.flatten().as_deref() != Some(ws) {
        return Err(sqlx::Error::Protocol(
            "not_found: This channel is no longer bound to that space".into(),
        ));
    }
    // A mapping of the thread to a room of another space is a leftover: it goes.
    sqlx::query(
        "DELETE FROM group_channel_rooms r WHERE r.group_channel_id = $1::uuid AND r.thread_id = $2
           AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = r.session_id AND s.workspace_id = $3::uuid)",
    )
    .bind(&group.id)
    .bind(thread)
    .bind(ws)
    .execute(&mut *tx)
    .await?;
    let room = crate::routes::rooms::create_room_in_tx(
        &mut tx,
        ws,
        &group.owner_user_id,
        &room_title,
        "space",
        &[],
    )
    .await
    .map_err(refusal)?;
    let mapped: Option<String> = sqlx::query_scalar(
        "INSERT INTO group_channel_rooms (group_channel_id, thread_id, session_id)
         VALUES ($1::uuid, $2, $3::uuid) ON CONFLICT DO NOTHING RETURNING session_id::text",
    )
    .bind(&group.id)
    .bind(thread)
    .bind(&room)
    .fetch_optional(&mut *tx)
    .await?;
    if mapped.is_none() {
        // Another message of the thread created its room first: drop ours.
        drop(tx);
        return bridged_room_of(&mut *db.acquire().await?, &group.id, thread)
            .await?
            .ok_or_else(|| {
                sqlx::Error::Protocol("resolveBridgedRoom: the thread's room vanished".into())
            });
    }
    spaces::audit(
        &mut tx,
        &group.owner_user_id,
        "space_content_changed",
        ws,
        Some(("room", &room)),
        json!({ "created": true, "title": room_title, "visibility": "space", "groupChannelId": group.id, "threadId": thread }),
    )
    .await
    .map_err(refusal)?;
    tx.commit().await?;
    Ok(room)
}

/// `resolveGroupSession`: the acting member's own session for the thread,
/// created in their default workspace — never another user's. A channel
/// bound to a space resolves to the thread's room instead.
pub(crate) async fn resolve_session(
    db: &PgPool,
    user: &str,
    group: &GroupChannel,
    thread: &str,
    title: Option<&str>,
    pinned: bool,
) -> Res<String> {
    let k = format!("{}:{thread}", group.id);
    if let Some(ws) = &group.workspace_id {
        let room = resolve_room(db, group, ws, thread, title).await?;
        remember_thread(k, true);
        return Ok(room);
    }
    let find = || {
        sqlx::query_scalar::<_, String>(
            "SELECT id::text FROM sessions WHERE user_id = $1::uuid AND group_channel_id = $2::uuid
               AND thread_id = $3 AND status = 'active' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(user)
        .bind(&group.id)
        .bind(thread)
        .fetch_optional(db)
    };
    if let Some(id) = find().await? {
        remember_thread(k, true);
        return Ok(id);
    }
    let ws = crate::pipeline::workspace::ensure_personal_default(db, user).await?;
    let default_title = format!(
        "{} thread",
        group.label.as_deref().unwrap_or(&group.channel_id)
    );
    let created: Result<String, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, workspace_id, channel_type, channel_id, thread_id, group_channel_id, title, status, pinned)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::uuid, $7, 'active', $8) RETURNING id::text",
    )
    .bind(user)
    .bind(&ws)
    .bind(&group.channel_type)
    .bind(&group.channel_id)
    .bind(thread)
    .bind(&group.id)
    .bind(title.unwrap_or(&default_title))
    .bind(pinned)
    .fetch_one(db)
    .await;
    let id = match created {
        Ok(id) => id,
        // Two messages of the member raced; the unique index let one through.
        Err(err) => find().await?.ok_or(err)?,
    };
    remember_thread(k, true);
    Ok(id)
}

// ── Who may ask, and the budget ──────────────────────────────────────────

/// `BridgeAccess`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Ok,
    NotMember,
    CannotAsk,
    Archived,
}

/// `bridgeAccess`: whether a linked member may start a turn in the bound
/// channel (membership read now).
pub(crate) async fn bridge_access(db: &PgPool, group: &GroupChannel, user: &str) -> Res<Access> {
    let Some(ws) = &group.workspace_id else {
        return Ok(Access::Ok);
    };
    let mut c = db.acquire().await?;
    let m = spaces::membership(&mut c, false, user, ws, Read::default())
        .await
        .map_err(refusal)?;
    let Some(m) = m else {
        return Ok(Access::NotMember);
    };
    // A guest reads only the rooms they are added to; a thread's room is open.
    if !can(Some(&m.role), "run_agent") || m.role == "guest" {
        return Ok(Access::CannotAsk);
    }
    if spaces::is_archived(&mut c, ws).await.map_err(refusal)? {
        return Ok(Access::Archived);
    }
    Ok(Access::Ok)
}

/// `bridgeHint`.
pub(crate) fn bridge_hint(access: Access) -> &'static str {
    match access {
        Access::NotMember => {
            "This channel is bound to an Octipus space you are not a member of, so I can't answer you here. Ask one of its owners for an invite."
        }
        Access::CannotAsk => {
            "This channel is bound to an Octipus space where your role can't ask me. Ask a space owner for a role that can."
        }
        Access::Archived | Access::Ok => {
            "The Octipus space this channel is bound to is archived, so I don't answer here any more."
        }
    }
}

/// `groupBudgetPause`: when the budget the channel's turns run under resets
/// (ISO), while it is used up. A bound channel answers to its space's
/// `space` budget, and only when the space sponsors its turns.
pub(crate) async fn budget_pause(db: &PgPool, group: &GroupChannel) -> Res<Option<String>> {
    let (filter, spend, bind) = match &group.workspace_id {
        Some(ws) => {
            let mode: Option<String> = sqlx::query_scalar(
                "SELECT agent_funding FROM workspaces WHERE id = $1::uuid AND kind = 'shared' LIMIT 1",
            )
            .bind(ws)
            .fetch_optional(db)
            .await?;
            if mode.as_deref() != Some("sponsored") {
                return Ok(None);
            }
            (
                "b.scope_kind = 'space' AND b.scope_ref = $1",
                "SELECT COALESCE(SUM(c.total_cost), 0)::float8 FROM cost_log c
                 WHERE c.workspace_id = $1::uuid AND c.funding = 'sponsor' AND c.created_at >= b.start_utc",
                ws.as_str(),
            )
        }
        None => (
            "b.scope_kind = 'group_channel' AND b.scope_ref = $1",
            "SELECT COALESCE(SUM(c.total_cost), 0)::float8 FROM cost_log c
             JOIN sessions s ON s.id = c.session_id
             WHERE s.group_channel_id = $1::uuid AND c.created_at >= b.start_utc",
            group.id.as_str(),
        ),
    };
    sqlx::query_scalar(AssertSqlSafe(format!(
        "WITH b AS (SELECT b.*,
             (CASE WHEN b.period = 'day' THEN date_trunc('day', now() AT TIME ZONE 'UTC')
                   ELSE date_trunc('month', now() AT TIME ZONE 'UTC') END) AT TIME ZONE 'UTC' AS start_utc
           FROM spend_budgets b WHERE {filter})
         SELECT to_char(max(b.start_utc + CASE WHEN b.period = 'day' THEN interval '1 day' ELSE interval '1 month' END)
                  AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
         FROM b WHERE (b.paused_at IS NOT NULL AND b.paused_at >= b.start_utc)
            OR ({spend}) >= b.limit_usd::float8"
    )))
    .bind(bind)
    .fetch_one(db)
    .await
}

// ── Hints ────────────────────────────────────────────────────────────────

const HINT_INTERVAL: Duration = Duration::from_hours(24);
const MAX_HINT_KEYS: usize = 5_000;
static HINTS: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

/// `shouldSendHint`: at most once a day per key, in memory.
pub(crate) fn should_send_hint(k: &str) -> bool {
    let mut h = HINTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if h.get(k).is_some_and(|at| at.elapsed() < HINT_INTERVAL) {
        return false;
    }
    h.insert(k.to_owned(), Instant::now());
    if h.len() > MAX_HINT_KEYS
        && let Some(oldest) = h.iter().min_by_key(|(_, at)| **at).map(|(k, _)| k.clone())
    {
        h.remove(&oldest);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_go_out_once_per_key() {
        assert!(should_send_hint("t:once:a"));
        assert!(!should_send_hint("t:once:a"));
        assert!(should_send_hint("t:once:b"));
    }

    #[test]
    fn group_rows_round_trip_through_json() {
        let v = json!({
            "id": "00000000-0000-4000-8000-000000000001", "channelType": "telegram", "channelId": "-100",
            "label": null, "ownerUserId": "u", "mode": "mention", "quietHoursStart": null, "quietHoursEnd": null,
            "timezone": "UTC", "maxUnpromptedPerDay": 4, "minMinutesBetween": 60, "lastUnpromptedAt": null,
            "unpromptedDay": null, "unpromptedCount": 0, "workspaceId": null, "listenIn": false,
            "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z"
        });
        let g = GroupChannel::parse(&v.to_string()).expect("parses");
        assert_eq!(g.to_value(), v);
        // A row without the field (a cached or older one) listens in.
        let mut old = v.clone();
        if let Some(m) = old.as_object_mut() {
            m.remove("listenIn");
        }
        assert!(
            GroupChannel::parse(&old.to_string())
                .expect("parses")
                .listen_in
        );
    }

    #[test]
    fn thread_cache_forgets_by_group() {
        remember_thread("g1:t".into(), true);
        remember_thread("g2:t".into(), true);
        forget_threads("g1");
        let t = THREADS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!t.contains_key("g1:t"));
        assert!(t.contains_key("g2:t"));
    }
}
