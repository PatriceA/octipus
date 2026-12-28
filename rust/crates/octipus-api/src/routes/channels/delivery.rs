//! Durable channel delivery (src/channels/delivery-queue.ts) over
//! `channel_deliveries`, and the target check it sends through
//! (`resolveTarget` / `deliver` of src/channels/ownership.ts).
//!
//! A row is retried on the `RETRY_DELAYS_MS` schedule; a target the user no
//! longer owns is dropped, an unresolved one fails and tells the user, and
//! the seventh failed attempt gives up and tells the user.
//!
//! A row's kind may check before a retry that it is still wanted and act
//! once it is sent (`registerDeliveryKind`'s `stillWanted` / `onSent`): the
//! only kind with hooks is `approval` (`super::approvals`).
//!
//! A Slack direct message has an id of its own, so the adapter notes whose
//! it is ([`remember_slack_dm`]) for these checks.

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::json;
use sqlx::PgPool;

use super::registry::{self, Outbound};
use super::teams;

/// `RETRY_DELAYS_MS`.
const RETRY_DELAYS_MS: [i64; 6] = [30_000, 60_000, 120_000, 300_000, 600_000, 1_200_000];
/// `MAX_ATTEMPTS`.
const MAX_ATTEMPTS: i32 = 7;
const STALE_SENDING_MS: i64 = 5 * 60_000;
const RETENTION_MS: i64 = 7 * 24 * 60 * 60_000;
const ORPHANED_LOCAL_ROW_MS: i64 = 2 * 60 * 60_000;
const FLUSH_BATCH: i64 = 25;
const RETENTION_SWEEP: Duration = Duration::from_hours(1);
const FLUSH_INTERVAL: Duration = Duration::from_secs(15);
const PROCESS_KEY: &str = "__process";

/// `EXTERNAL_CHANNEL_TYPES`.
pub(crate) const EXTERNAL: [&str; 7] = [
    "telegram",
    "slack",
    "discord",
    "mattermost",
    "teams",
    "whatsapp",
    "email",
];

const NOT_ALLOWED: &str = "not linked to you and not an approved shared destination; ask an admin to add it under Admin → Notification destinations";
const TEAMS_UNRESOLVED: &str = "the Teams conversation cannot be resolved yet; the user must message the bot in Teams once (after a restart or before the first send)";

/// `PROCESS_ID`: rows queued as process-local belong to this process.
static PROCESS_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// `DeliveryResult`'s failure reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    NotAllowed,
    Unresolved,
    SendFailed,
}

/// `DeliveryResult`: `Ok(target)` or the reason and message.
pub(crate) type Delivery = Result<String, (Reason, String)>;

/// `retryDelay(attempts)`.
fn retry_delay(attempts: i32) -> i64 {
    let i = usize::try_from(attempts.clamp(1, 6) - 1).unwrap_or(0);
    RETRY_DELAYS_MS[i]
}

fn blocked(target: &str, reason: Reason) -> (Reason, String) {
    let message = if reason == Reason::Unresolved {
        format!("{target}: {TEAMS_UNRESOLVED}")
    } else {
        format!("{target} is {NOT_ALLOWED}")
    };
    (reason, message)
}

/// A Slack direct message has an id of its own (`D…`), not that of the
/// person in it, so the adapter notes whose it is.
const SLACK_DM: &str = "slack:dm:";

/// Keeps that the direct message `chat` is the one with `slack_user`.
pub(crate) async fn remember_slack_dm(
    db: &PgPool,
    chat: &str,
    slack_user: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO kv_store (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(format!("{SLACK_DM}{chat}"))
    .bind(slack_user)
    .execute(db)
    .await
    .map(drop)
}

/// Slack can send a DM to a user ID, while replies carry the conversation ID.
pub(super) async fn slack_dm_identity(
    db: &PgPool,
    chat: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(format!("{SLACK_DM}{chat}"))
        .fetch_optional(db)
        .await
}

/// `chat` is the Slack direct message with a verified identity of `user`.
pub(crate) async fn owns_slack_dm(
    db: &PgPool,
    user: &str,
    chat: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM kv_store k JOIN channel_identities i
               ON i.channel_type = 'slack' AND i.external_id = k.value
             WHERE k.key = $2 AND i.user_id = $1::uuid AND i.verified_at IS NOT NULL)",
    )
    .bind(user)
    .bind(format!("{SLACK_DM}{chat}"))
    .fetch_one(db)
    .await
}

/// `resolveTarget` for an outside chat: a verified identity of the user, or
/// an approved shared destination of their organisations. `Ok(ids)` names
/// what to send to: the chat itself, or for a Teams identity (aadObjectId)
/// the user's stored 1:1 conversations with the bot.
pub(crate) async fn allowed(
    db: &PgPool,
    user: &str,
    kind: &str,
    id: &str,
) -> Result<Result<Vec<String>, (Reason, String)>, sqlx::Error> {
    let target = format!("{kind}:{id}");
    if kind.is_empty() || id.is_empty() || !EXTERNAL.contains(&kind) {
        return Ok(Err(blocked(&target, Reason::NotAllowed)));
    }
    let owned = |ext: String| {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM channel_identities WHERE user_id = $1::uuid AND channel_type = $2
                 AND external_id = $3 AND verified_at IS NOT NULL)",
        )
        .bind(user)
        .bind(kind)
        .bind(ext)
        .fetch_one(db)
    };
    let listed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM notification_destinations d WHERE d.channel_type = $2 AND d.channel_id = $3
             AND (d.org_id IS NULL OR d.org_id IN (SELECT org_id FROM org_members WHERE user_id = $1::uuid)))",
    )
    .bind(user)
    .bind(kind)
    .bind(id)
    .fetch_one(db)
    .await?;
    let direct = || Ok(Ok(vec![id.to_owned()]));
    if kind != "teams" {
        return if listed
            || owned(id.to_owned()).await?
            || (kind == "slack" && owns_slack_dm(db, user, id).await?)
        {
            direct()
        } else {
            Ok(Err(blocked(&target, Reason::NotAllowed)))
        };
    }
    teams::ensure_loaded(db).await;
    if owned(id.to_owned()).await? {
        let conversations = teams::personal_conversations_for(id);
        return Ok(if conversations.is_empty() {
            Err(blocked(&target, Reason::Unresolved))
        } else {
            Ok(conversations)
        });
    }
    if listed {
        return direct();
    }
    if let Some(teams_user) = teams::personal_conversation_user(id) {
        return if owned(teams_user).await? {
            direct()
        } else {
            Ok(Err(blocked(&target, Reason::NotAllowed)))
        };
    }
    let reason = if teams::has_conversation(id) {
        Reason::NotAllowed
    } else {
        Reason::Unresolved
    };
    Ok(Err(blocked(&target, reason)))
}

/// The chat is one of `user`'s own verified private chats now: the chat
/// itself is a verified identity, or a Slack direct message or a stored
/// Teams 1:1 conversation with one. An approved shared destination does not count.
pub(crate) async fn owns_chat(
    db: &PgPool,
    user: &str,
    kind: &str,
    chat: &str,
) -> Result<bool, sqlx::Error> {
    let owned = |ext: String| {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM channel_identities WHERE user_id = $1::uuid AND channel_type = $2
                 AND external_id = $3 AND verified_at IS NOT NULL)",
        )
        .bind(user)
        .bind(kind)
        .bind(ext)
        .fetch_one(db)
    };
    if kind.is_empty() || chat.is_empty() {
        return Ok(false);
    }
    if kind == "slack" {
        return Ok(owned(chat.to_owned()).await? || owns_slack_dm(db, user, chat).await?);
    }
    if kind != "teams" {
        return owned(super::continues::canonical_chat(db, kind, user, chat).await?).await;
    }
    teams::ensure_loaded(db).await;
    match teams::personal_conversation_user(chat) {
        Some(teams_user) => owned(teams_user).await,
        None => Ok(false),
    }
}

/// `deliver(scope, channelType, channelId, message)`.
pub(crate) async fn deliver(
    db: &PgPool,
    user: &str,
    kind: &str,
    id: &str,
    msg: &Outbound,
) -> Delivery {
    send(db, user, kind, id, msg, None).await
}

/// [`deliver`] of what a run of `session` has to say: a reply to it in the
/// chat carries that session on ([`super::continues`]).
pub(crate) async fn deliver_from(
    db: &PgPool,
    user: &str,
    kind: &str,
    id: &str,
    msg: &Outbound,
    session: &str,
) -> Delivery {
    send(db, user, kind, id, msg, Some(session)).await
}

async fn send(
    db: &PgPool,
    user: &str,
    kind: &str,
    id: &str,
    msg: &Outbound,
    session: Option<&str>,
) -> Delivery {
    let target = format!("{kind}:{id}");
    let ids = match allowed(db, user, kind, id).await {
        Ok(Ok(ids)) => ids,
        Ok(Err(b)) => return Err(b),
        Err(e) => return Err((Reason::SendFailed, e.to_string())),
    };
    let Some(channel) = registry::get(kind) else {
        return Err((Reason::SendFailed, format!("Channel {kind} not registered")));
    };
    for id in ids {
        let Some(session) = session else {
            if let Err(e) = channel.send(&id, msg).await {
                return Err((Reason::SendFailed, e));
            }
            continue;
        };
        let private = owns_chat(db, user, kind, &id)
            .await
            .map_err(|error| (Reason::SendFailed, error.to_string()))?;
        let mut msg = msg.clone();
        if private {
            msg.content
                .push_str("\n\nReply to this message to continue in the original session.");
        }
        let sent = super::continues::send_parts(channel.as_ref(), &id, &msg)
            .await
            .map_err(|e| (Reason::SendFailed, e))?;
        if private
            && let Err(err) = super::continues::remember(db, kind, user, &id, &sent, session).await
        {
            tracing::warn!(%err, kind, "A reply to this message will not continue its conversation");
        }
    }
    Ok(target)
}

/// `deliverDurably`: send now; a failed send to a registered outside
/// channel is queued for retry. `Ok(Some(id))` names the queued row.
#[allow(clippy::too_many_arguments)] // `deliverDurably`'s input, flattened
pub(crate) async fn deliver_durably(
    db: &PgPool,
    user: &str,
    kind: &str,
    id: &str,
    msg: &Outbound,
    job_kind: &str,
    process_local: bool,
    job_meta: &serde_json::Value,
) -> (Delivery, Option<String>) {
    let result = deliver(db, user, kind, id, msg).await;
    let Err((Reason::SendFailed, error)) = &result else {
        return (result, None);
    };
    if !EXTERNAL.contains(&kind) || registry::get(kind).is_none() {
        return (result, None);
    }
    let mut meta = if job_meta.is_object() {
        job_meta.clone()
    } else {
        json!({})
    };
    if process_local {
        meta[PROCESS_KEY] = json!(PROCESS_ID.as_str());
    }
    let row: Result<String, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO channel_deliveries (user_id, channel_type, channel_id, content, thread_id, kind, meta,
           attempts, last_error, next_attempt_at)
         VALUES ($1::uuid, $2, $3, $4, $5, $6, $7::jsonb, 1, $8, now() + $9::bigint * interval '1 millisecond')
         RETURNING id::text",
    )
    .bind(user)
    .bind(kind)
    .bind(id)
    .bind(&msg.content)
    .bind(msg.thread_id.as_deref())
    .bind(job_kind)
    .bind(meta.to_string())
    .bind(error)
    .bind(retry_delay(1))
    .fetch_one(db)
    .await;
    match row {
        Ok(row) => {
            tracing::warn!(user, kind, delivery_id = %row, error = %error, "Channel send failed; queued for retry");
            (result, Some(row))
        }
        Err(err) => {
            tracing::error!(%err, user, kind, "Channel send failed and could not be queued for retry");
            (result, None)
        }
    }
}

/// A claimed row.
#[derive(Debug, Clone)]
struct Row {
    id: String,
    user_id: String,
    channel_type: String,
    channel_id: String,
    content: String,
    thread_id: Option<String>,
    kind: String,
    owner: Option<String>,
    attempts: i32,
    minutes: i64,
    meta: serde_json::Value,
}

/// `FlushResult`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Flushed {
    pub(crate) sent: u32,
    pub(crate) retry: u32,
    pub(crate) failed: u32,
    pub(crate) dropped: u32,
}

#[derive(Clone, Copy)]
enum Outcome {
    Sent,
    Retry,
    Failed,
    Dropped,
}

impl Flushed {
    fn add(&mut self, o: Outcome) {
        match o {
            Outcome::Sent => self.sent += 1,
            Outcome::Retry => self.retry += 1,
            Outcome::Failed => self.failed += 1,
            Outcome::Dropped => self.dropped += 1,
        }
    }
}

async fn finish(
    db: &PgPool,
    id: &str,
    status: &str,
    attempts: Option<i32>,
    error: Option<&str>,
    sent: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE channel_deliveries SET status = $2, updated_at = now(),
           attempts = COALESCE($3, attempts), last_error = COALESCE($4, last_error),
           sent_at = CASE WHEN $5 THEN now() ELSE sent_at END
         WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(status)
    .bind(attempts)
    .bind(error)
    .bind(sent)
    .execute(db)
    .await
    .map(|_| ())
}

/// `reportGaveUp`: the owner's `channel_delivery_failed` notification.
async fn report_gave_up(
    db: &PgPool,
    row: &Row,
    attempts: i32,
    error: &str,
) -> Result<(), sqlx::Error> {
    let preview = if row.content.encode_utf16().count() > 200 {
        let units: Vec<u16> = row.content.encode_utf16().take(200).collect();
        format!("{}…", String::from_utf16_lossy(&units))
    } else {
        row.content.clone()
    };
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, NULL, 'channel_delivery_failed', $2, $3, $4::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(&row.user_id)
    .bind(format!("A message to {} could not be delivered", row.channel_type))
    .bind(format!(
        "Tried {attempts} times over {} minutes. Last error: {error}\n\n{preview}",
        row.minutes
    ))
    .bind(
        json!({ "deliveryId": row.id, "channelType": row.channel_type, "channelId": row.channel_id, "kind": row.kind })
            .to_string(),
    )
    .execute(db)
    .await
    .map(|_| ())
}

async fn retry_or_fail(db: &PgPool, row: &Row, error: &str) -> Result<Outcome, sqlx::Error> {
    let attempts = row.attempts + 1;
    if attempts >= MAX_ATTEMPTS {
        finish(db, &row.id, "failed", Some(attempts), Some(error), false).await?;
        report_gave_up(db, row, attempts, error).await?;
        return Ok(Outcome::Failed);
    }
    sqlx::query(
        "UPDATE channel_deliveries SET status = 'pending', attempts = $2, last_error = $3, updated_at = now(),
           next_attempt_at = now() + $4::bigint * interval '1 millisecond'
         WHERE id = $1::uuid",
    )
    .bind(&row.id)
    .bind(attempts)
    .bind(error)
    .bind(retry_delay(attempts))
    .execute(db)
    .await?;
    Ok(Outcome::Retry)
}

/// `attempt(row)`.
async fn attempt(db: &PgPool, row: &Row) -> Result<Outcome, sqlx::Error> {
    if row
        .owner
        .as_deref()
        .is_some_and(|o| o != PROCESS_ID.as_str())
    {
        finish(
            db,
            &row.id,
            "dropped",
            None,
            Some("queued by a process that has ended"),
            false,
        )
        .await?;
        return Ok(Outcome::Dropped);
    }
    // ponytail: kinds are matched here; a registry when a second kind has hooks.
    let approval = row.kind == "approval";
    // KI #68: the prompt is recorded before it can be seen, so a reply
    // typed while the send is in flight answers it. A failed record is an
    // error here: `flush` requeues the row and nothing is sent.
    if approval
        && !super::approvals::claim_send(
            db,
            &row.user_id,
            &row.channel_type,
            &row.channel_id,
            &row.meta,
        )
        .await?
    {
        finish(
            db,
            &row.id,
            "dropped",
            None,
            Some("no longer wanted"),
            false,
        )
        .await?;
        return Ok(Outcome::Dropped);
    }
    let msg = Outbound {
        content: row.content.clone(),
        thread_id: row.thread_id.clone(),
        reply_to: None,
        attachments: Vec::new(),
    };
    let (user, kind, chat) = (&row.user_id, &row.channel_type, &row.channel_id);
    let sent = match row.meta["session"].as_str() {
        Some(session) => deliver_from(db, user, kind, chat, &msg, session).await,
        None => deliver(db, user, kind, chat, &msg).await,
    };
    if approval && sent.is_err() {
        super::approvals::unsent(&row.user_id, &row.channel_type, &row.channel_id, &row.meta);
    }
    match sent {
        Ok(_) => {
            finish(db, &row.id, "sent", Some(row.attempts + 1), None, true).await?;
            Ok(Outcome::Sent)
        }
        Err((Reason::NotAllowed, e)) => {
            finish(
                db,
                &row.id,
                "dropped",
                Some(row.attempts + 1),
                Some(&e),
                false,
            )
            .await?;
            Ok(Outcome::Dropped)
        }
        Err((Reason::Unresolved, e)) => {
            let attempts = row.attempts + 1;
            finish(db, &row.id, "failed", Some(attempts), Some(&e), false).await?;
            report_gave_up(db, row, attempts, &e).await?;
            Ok(Outcome::Failed)
        }
        Err((Reason::SendFailed, e)) => retry_or_fail(db, row, &e).await,
    }
}

type Claimed = (
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    i32,
    i64,
    String,
);

/// `flushDeliveries()`: one batch of due rows; `sweep` also drops settled
/// rows older than a week.
pub(crate) async fn flush(db: &PgPool, sweep: bool) -> Result<Flushed, sqlx::Error> {
    let rows: Vec<Claimed> = sqlx::query_as(
        "UPDATE channel_deliveries SET status = 'sending', updated_at = now()
          WHERE id IN (SELECT id FROM channel_deliveries
                        WHERE status = 'pending' AND next_attempt_at <= now()
                          AND (meta ->> $1 IS NULL OR meta ->> $1 = $2
                               OR created_at < now() - $3::bigint * interval '1 millisecond')
                        ORDER BY next_attempt_at LIMIT $4 FOR UPDATE SKIP LOCKED)
          RETURNING id::text, user_id::text, channel_type, channel_id, content, thread_id, kind,
            meta ->> $1, attempts, (extract(epoch FROM now() - created_at) / 60)::bigint,
            coalesce(meta, '{}'::jsonb)::text",
    )
    .bind(PROCESS_KEY)
    .bind(PROCESS_ID.as_str())
    .bind(ORPHANED_LOCAL_ROW_MS)
    .bind(FLUSH_BATCH)
    .fetch_all(db)
    .await?;
    let mut out = Flushed::default();
    let claimed = rows.len();
    for (
        id,
        user_id,
        channel_type,
        channel_id,
        content,
        thread_id,
        kind,
        owner,
        attempts,
        minutes,
        meta,
    ) in rows
    {
        let row = Row {
            id,
            user_id,
            channel_type,
            channel_id,
            content,
            thread_id,
            kind,
            owner,
            attempts,
            minutes,
            meta: serde_json::from_str(&meta).unwrap_or_default(),
        };
        let _ = sqlx::query("UPDATE channel_deliveries SET updated_at = now() WHERE id = $1::uuid")
            .bind(&row.id)
            .execute(db)
            .await;
        match attempt(db, &row).await {
            Ok(o) => out.add(o),
            Err(err) => {
                tracing::error!(%err, delivery_id = %row.id, "Delivery retry failed unexpectedly");
                match retry_or_fail(db, &row, &err.to_string()).await {
                    Ok(o) => out.add(o),
                    Err(e) => {
                        tracing::error!(err = %e, delivery_id = %row.id, "Could not record the failed attempt; the stale-sending sweep will requeue it");
                        out.retry += 1;
                    }
                }
            }
        }
    }
    if sweep {
        sqlx::query(
            "DELETE FROM channel_deliveries WHERE status IN ('sent', 'failed', 'dropped')
               AND updated_at < now() - $1::bigint * interval '1 millisecond'",
        )
        .bind(RETENTION_MS)
        .execute(db)
        .await?;
    }
    if claimed > 0 {
        tracing::info!(
            sent = out.sent,
            retry = out.retry,
            failed = out.failed,
            dropped = out.dropped,
            "Channel delivery retries"
        );
    }
    Ok(out)
}

/// `requeueStaleSending()`.
pub(crate) async fn requeue_stale(db: &PgPool) -> Result<u64, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE channel_deliveries SET status = 'pending', updated_at = now()
          WHERE status = 'sending' AND updated_at < now() - $1::bigint * interval '1 millisecond'",
    )
    .bind(STALE_SENDING_MS)
    .execute(db)
    .await?
    .rows_affected();
    if n > 0 {
        tracing::warn!(
            requeued = n,
            "Requeued channel deliveries left mid-send by an earlier process"
        );
    }
    Ok(n)
}

/// `startDeliveryQueue()`: a pass every 15 s, passes never overlap.
pub(crate) async fn run(db: PgPool) {
    let mut last_sweep: Option<tokio::time::Instant> = None;
    let mut tick = tokio::time::interval(FLUSH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let sweep = last_sweep.is_none_or(|t| t.elapsed() >= RETENTION_SWEEP);
        if sweep {
            last_sweep = Some(tokio::time::Instant::now());
        }
        let pass = async {
            requeue_stale(&db).await?;
            flush(&db, sweep).await
        };
        if let Err(err) = pass.await {
            tracing::error!(%err, "Channel delivery retry pass failed");
        }
    }
}

/// The `meta` JSON a test row carries.
#[cfg(test)]
pub(crate) fn process_meta() -> serde_json::Value {
    json!({ PROCESS_KEY: PROCESS_ID.as_str() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_schedule_follows_node() {
        assert_eq!(retry_delay(1), 30_000);
        assert_eq!(retry_delay(6), 1_200_000);
        assert_eq!(retry_delay(9), 1_200_000);
        assert_eq!(retry_delay(0), 30_000);
        assert_eq!(
            MAX_ATTEMPTS,
            i32::try_from(RETRY_DELAYS_MS.len()).unwrap() + 1
        );
        assert_eq!(
            blocked("teams:x", Reason::Unresolved).1,
            format!("teams:x: {TEAMS_UNRESOLVED}")
        );
        assert!(process_meta()[PROCESS_KEY].is_string());
    }
}
