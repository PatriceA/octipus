//! Messages waiting for their session's turn, kept durably (steering v2,
//! S5 and S6; table `session_followups`).
//!
//! A queued `chat.send` is written here before it waits. When a turn comes
//! up for its owner, the owner's first pending row by position is claimed
//! (`pending` → `dispatching`) and runs; afterwards it is `dispatched`. So
//! moving a row only changes positions, and the content that runs is what
//! the row holds then: an edit saved while the message waited is what runs.
//! A row under edit (`held_until` in the future) holds the queue until it is
//! saved, given up or lapses.
//!
//! After a restart, `pending` rows run again in order and a `dispatching`
//! row becomes `interrupted`: it is listed, never replayed, since part of it
//! may already have run.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use super::store::StoreError;

/// How long an edit holds a message before it lapses and the message runs
/// with the text it had.
pub const HOLD_FOR: Duration = Duration::from_mins(2);

/// A row's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowupStatus {
    Pending,
    Dispatching,
    Dispatched,
    Cancelled,
    Interrupted,
}

impl FollowupStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dispatching => "dispatching",
            Self::Dispatched => "dispatched",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "dispatching" => Self::Dispatching,
            "dispatched" => Self::Dispatched,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => Self::Pending,
        }
    }
}

/// A message to keep while it waits.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewFollowup {
    pub session_id: String,
    pub owner_id: String,
    pub content: String,
    pub has_files: bool,
    /// The session files it carries (`fileRefs`), handed to its turn.
    pub file_refs: Vec<Value>,
    pub mode: String,
    pub turn_id: Option<String>,
    pub spoken: bool,
    pub output_mode: Option<String>,
    /// The client it came from (`webchat`, `tui`, …): the turn's channel.
    pub source: String,
    /// The connection's workspace: a command in a chat without one works there.
    /// The chat's own is kept in its place when it has one.
    pub workspace_id: Option<String>,
    /// Tell the user's phones when its turn ended.
    pub notify: bool,
}

/// A kept message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followup {
    pub id: String,
    pub session_id: String,
    pub owner_id: String,
    pub content: String,
    pub has_files: bool,
    /// The session files it carries (`fileRefs`), handed to its turn.
    pub file_refs: Vec<Value>,
    pub mode: String,
    pub turn_id: Option<String>,
    pub spoken: bool,
    pub output_mode: Option<String>,
    pub source: String,
    pub workspace_id: Option<String>,
    pub notify: bool,
    pub position: i64,
    pub status: FollowupStatus,
    pub held_until: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl Followup {
    /// What `chat.queue.list` shows of it: never another owner's rows.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "content": self.content,
            "status": self.status.as_str(),
            "position": self.position,
            "mode": self.mode,
            "hasFiles": self.has_files,
            "createdAt": self.created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        });
        if let Some(t) = &self.turn_id {
            v["turnId"] = json!(t);
        }
        if let Some(h) = self.held_until.filter(|h| *h > Utc::now()) {
            v["heldUntil"] = json!(h.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
        v
    }
}

/// What the head of an owner's queue holds when their turn comes up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// Claimed: it is `dispatching` now and runs.
    Row(Box<Followup>),
    /// The head row is being edited; check again after this long at most.
    Held(Duration),
    /// No pending row (it was cancelled or promoted to a steer).
    Empty,
}

/// The answer of a queue operation (`done | dispatched | missing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Done,
    /// It already went out: the operation changes nothing.
    Dispatched,
    /// Not this owner's, or no such row.
    Missing,
}

impl Answer {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Dispatched => "dispatched",
            Self::Missing => "missing",
        }
    }

    fn of(status: Option<FollowupStatus>) -> Self {
        match status {
            None | Some(FollowupStatus::Cancelled) => Self::Missing,
            Some(FollowupStatus::Pending | FollowupStatus::Interrupted) => Self::Done,
            Some(FollowupStatus::Dispatching | FollowupStatus::Dispatched) => Self::Dispatched,
        }
    }
}

/// What a restart left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovered {
    /// To run again, by session and position.
    pub pending: Vec<Followup>,
    /// `dispatching` rows marked `interrupted`.
    pub interrupted: u64,
}

/// The queue's storage, behind a trait so the service runs on Postgres or a
/// test store.
pub trait FollowupStore: Send + Sync {
    /// Keep a message at the end of its session's queue.
    fn add<'a>(&'a self, new: &'a NewFollowup) -> BoxFuture<'a, Result<Followup, StoreError>>;
    /// Keep a message where it would stand had it been kept when it was sent
    /// (`sent_at`): before the session's pending rows kept after that, which
    /// move one place down. An unread steer goes back this way (S8).
    fn add_at<'a>(
        &'a self,
        new: &'a NewFollowup,
        sent_at: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Followup, StoreError>>;
    /// Claim the owner's first pending row of the session placed after
    /// `after` (rows up to a `/stop`'s fence are being cancelled).
    fn claim_next<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        after: i64,
    ) -> BoxFuture<'a, Result<Claim, StoreError>>;
    /// Claim one pending row by id (a promotion to a steer).
    fn claim<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Result<Followup, Answer>, StoreError>>;
    /// Claim one pending row by id unless it is under edit (a parked message
    /// joining its turn, S5 point 5): a held row answers `Done`, still
    /// pending.
    fn claim_unheld<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Result<Followup, Answer>, StoreError>>;
    /// Cancel a claimed row in one write (a parked message a `/stop` reached
    /// while it was being taken); the row is returned when it was.
    fn cancel_claimed<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Followup>, StoreError>>;
    /// Put a claimed row back where it was (a promotion that did not steer).
    fn unclaim<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>>;
    /// A claimed row went out.
    fn dispatched<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Cancel the owner's pending rows of the session placed up to `up_to`
    /// (`/stop`), returned in queue order.
    fn cancel_pending<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        up_to: i64,
    ) -> BoxFuture<'a, Result<Vec<Followup>, StoreError>>;
    /// The owner's waiting, running and interrupted rows, in queue order.
    fn list<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Followup>, StoreError>>;
    /// Start an edit: the row does not start before the hold ends.
    fn hold<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Answer, StoreError>>;
    /// Save an edit: the text is replaced and the hold ends. `None` gives the
    /// edit up and keeps the text.
    fn release<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
        content: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Answer, StoreError>>;
    /// Cancel one pending or interrupted row; the row is returned when it was.
    fn cancel<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<(Answer, Option<Followup>), StoreError>>;
    /// Put the owner's pending rows in this order: listed ids first, the
    /// others after them in their order. Ids that are not pending are left
    /// out. Returns whether anything is pending.
    fn reorder<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        ids: &'a [String],
    ) -> BoxFuture<'a, Result<bool, StoreError>>;
    /// After a restart: mark `dispatching` rows `interrupted`, forget day-old
    /// finished rows, and return the pending ones.
    fn recover(&self) -> BoxFuture<'_, Result<Recovered, StoreError>>;
}

/// [`FollowupStore`] on Postgres.
#[derive(Debug, Clone)]
pub struct PgFollowups(pub PgPool);

const COLUMNS: &str = "id::text, session_id::text, owner_id::text, content, has_files, mode,
    turn_id, spoken, output_mode, source, position, status,
    (extract(epoch FROM held_until) * 1000)::int8, (extract(epoch FROM created_at) * 1000)::int8,
    file_refs::text, workspace_id::text, notify";

fn read(r: &sqlx::postgres::PgRow) -> Followup {
    Followup {
        id: r.get(0),
        session_id: r.get(1),
        owner_id: r.get(2),
        content: r.get(3),
        has_files: r.get(4),
        mode: r.get(5),
        turn_id: r.get(6),
        spoken: r.get(7),
        output_mode: r.get(8),
        source: r.get(9),
        position: r.get(10),
        status: FollowupStatus::parse(r.get::<&str, _>(11)),
        held_until: r
            .get::<Option<i64>, _>(12)
            .and_then(DateTime::from_timestamp_millis),
        created_at: DateTime::from_timestamp_millis(r.get(13)).unwrap_or_default(),
        file_refs: serde_json::from_str(r.get::<&str, _>(14)).unwrap_or_default(),
        workspace_id: r.get(15),
        notify: r.get(16),
    }
}

fn err(e: &sqlx::Error) -> StoreError {
    e.to_string()
}

fn uuid_ok(ids: &[&str]) -> bool {
    ids.iter().all(|id| uuid::Uuid::parse_str(id).is_ok())
}

impl PgFollowups {
    async fn status(&self, id: &str, owner_id: &str) -> Result<Option<FollowupStatus>, StoreError> {
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM session_followups WHERE id = $1::uuid AND owner_id = $2::uuid",
        )
        .bind(id)
        .bind(owner_id)
        .fetch_optional(&self.0)
        .await
        .map_err(|e| err(&e))?;
        Ok(status.as_deref().map(FollowupStatus::parse))
    }
}

impl FollowupStore for PgFollowups {
    fn add<'a>(&'a self, new: &'a NewFollowup) -> BoxFuture<'a, Result<Followup, StoreError>> {
        Box::pin(async move {
            // One position per session, taken under the session row's lock.
            let mut tx = self.0.begin().await.map_err(|e| err(&e))?;
            sqlx::query("SELECT 1 FROM sessions WHERE id = $1::uuid FOR UPDATE")
                .bind(&new.session_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| err(&e))?;
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO session_followups
                   (session_id, owner_id, content, has_files, mode, turn_id, spoken, output_mode, source, file_refs, workspace_id, notify, position)
                 VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9, $10::jsonb,
                   coalesce((SELECT workspace_id FROM sessions WHERE id = $1::uuid), $11::uuid), $12,
                   (SELECT coalesce(max(position), 0) + 1 FROM session_followups WHERE session_id = $1::uuid))
                 RETURNING {COLUMNS}"
            )))
            .bind(&new.session_id)
            .bind(&new.owner_id)
            .bind(&new.content)
            .bind(new.has_files)
            .bind(&new.mode)
            .bind(&new.turn_id)
            .bind(new.spoken)
            .bind(&new.output_mode)
            .bind(&new.source)
            .bind(Value::Array(new.file_refs.clone()).to_string())
            .bind(&new.workspace_id)
            .bind(new.notify)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            tx.commit().await.map_err(|e| err(&e))?;
            Ok(read(&row))
        })
    }

    fn add_at<'a>(
        &'a self,
        new: &'a NewFollowup,
        sent_at: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Followup, StoreError>> {
        Box::pin(async move {
            let sent_ms = sent_at.timestamp_millis();
            let mut tx = self.0.begin().await.map_err(|e| err(&e))?;
            sqlx::query("SELECT 1 FROM sessions WHERE id = $1::uuid FOR UPDATE")
                .bind(&new.session_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| err(&e))?;
            let at: Option<i64> = sqlx::query_scalar(
                "SELECT min(position) FROM session_followups
                  WHERE session_id = $1::uuid AND status = 'pending'
                    AND created_at > to_timestamp($2::int8 / 1000.0)",
            )
            .bind(&new.session_id)
            .bind(sent_ms)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            if let Some(at) = at {
                sqlx::query(
                    "UPDATE session_followups SET position = position + 1
                      WHERE session_id = $1::uuid AND position >= $2",
                )
                .bind(&new.session_id)
                .bind(at)
                .execute(&mut *tx)
                .await
                .map_err(|e| err(&e))?;
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO session_followups
                   (session_id, owner_id, content, has_files, mode, turn_id, spoken, output_mode, source, file_refs, position, created_at, workspace_id, notify)
                 VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9, $10::jsonb,
                   coalesce($11, (SELECT coalesce(max(position), 0) + 1 FROM session_followups WHERE session_id = $1::uuid)),
                   to_timestamp($12::int8 / 1000.0),
                   coalesce((SELECT workspace_id FROM sessions WHERE id = $1::uuid), $13::uuid), $14)
                 RETURNING {COLUMNS}"
            )))
            .bind(&new.session_id)
            .bind(&new.owner_id)
            .bind(&new.content)
            .bind(new.has_files)
            .bind(&new.mode)
            .bind(&new.turn_id)
            .bind(new.spoken)
            .bind(&new.output_mode)
            .bind(&new.source)
            .bind(Value::Array(new.file_refs.clone()).to_string())
            .bind(at)
            .bind(sent_ms)
            .bind(&new.workspace_id)
            .bind(new.notify)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            tx.commit().await.map_err(|e| err(&e))?;
            Ok(read(&row))
        })
    }

    fn claim_next<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        after: i64,
    ) -> BoxFuture<'a, Result<Claim, StoreError>> {
        Box::pin(async move {
            let mut tx = self.0.begin().await.map_err(|e| err(&e))?;
            let head = sqlx::query(
                "SELECT id::text, extract(epoch FROM held_until - now())::float8
                   FROM session_followups
                  WHERE session_id = $1::uuid AND owner_id = $2::uuid AND status = 'pending'
                    AND position > $3
                  ORDER BY position LIMIT 1 FOR UPDATE",
            )
            .bind(session_id)
            .bind(owner_id)
            .bind(after)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            let Some(head) = head else {
                return Ok(Claim::Empty);
            };
            let id: String = head.get(0);
            if let Some(left) = head.get::<Option<f64>, _>(1).filter(|s| *s > 0.0) {
                return Ok(Claim::Held(Duration::from_secs_f64(
                    left.min(HOLD_FOR.as_secs_f64()),
                )));
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE session_followups SET status = 'dispatching', held_until = NULL, updated_at = now()
                  WHERE id = $1::uuid RETURNING {COLUMNS}"
            )))
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            tx.commit().await.map_err(|e| err(&e))?;
            Ok(Claim::Row(Box::new(read(&row))))
        })
    }

    fn claim<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Result<Followup, Answer>, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[id, owner_id]) {
                return Ok(Err(Answer::Missing));
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE session_followups SET status = 'dispatching', held_until = NULL, updated_at = now()
                  WHERE id = $1::uuid AND owner_id = $2::uuid AND status = 'pending' RETURNING {COLUMNS}"
            )))
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&self.0)
            .await
            .map_err(|e| err(&e))?;
            match row {
                Some(r) => Ok(Ok(read(&r))),
                None => Ok(Err(match self.status(id, owner_id).await? {
                    Some(FollowupStatus::Interrupted) => Answer::Missing,
                    other => Answer::of(other),
                })),
            }
        })
    }

    fn claim_unheld<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Result<Followup, Answer>, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[id, owner_id]) {
                return Ok(Err(Answer::Missing));
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE session_followups SET status = 'dispatching', updated_at = now()
                  WHERE id = $1::uuid AND owner_id = $2::uuid AND status = 'pending'
                    AND (held_until IS NULL OR held_until <= now()) RETURNING {COLUMNS}"
            )))
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&self.0)
            .await
            .map_err(|e| err(&e))?;
            match row {
                Some(r) => Ok(Ok(read(&r))),
                None => Ok(Err(match self.status(id, owner_id).await? {
                    Some(FollowupStatus::Interrupted) => Answer::Missing,
                    other => Answer::of(other),
                })),
            }
        })
    }

    fn cancel_claimed<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Followup>, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[id]) {
                return Ok(None);
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE session_followups SET status = 'cancelled', held_until = NULL, updated_at = now()
                  WHERE id = $1::uuid AND status = 'dispatching' RETURNING {COLUMNS}"
            )))
            .bind(id)
            .fetch_optional(&self.0)
            .await
            .map_err(|e| err(&e))?;
            Ok(row.as_ref().map(read))
        })
    }

    fn unclaim<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query(
                "UPDATE session_followups SET status = 'pending', updated_at = now()
                  WHERE id = $1::uuid AND status = 'dispatching'",
            )
            .bind(id)
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?;
            Ok(())
        })
    }

    fn dispatched<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query(
                "UPDATE session_followups SET status = 'dispatched', updated_at = now()
                  WHERE id = $1::uuid AND status = 'dispatching'",
            )
            .bind(id)
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?;
            Ok(())
        })
    }

    fn cancel_pending<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        up_to: i64,
    ) -> BoxFuture<'a, Result<Vec<Followup>, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[session_id, owner_id]) {
                return Ok(Vec::new());
            }
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE session_followups SET status = 'cancelled', held_until = NULL, updated_at = now()
                  WHERE session_id = $1::uuid AND owner_id = $2::uuid AND status = 'pending'
                    AND position <= $3
                  RETURNING {COLUMNS}"
            )))
            .bind(session_id)
            .bind(owner_id)
            .bind(up_to)
            .fetch_all(&self.0)
            .await
            .map_err(|e| err(&e))?;
            let mut out: Vec<Followup> = rows.iter().map(read).collect();
            out.sort_by_key(|f| f.position);
            Ok(out)
        })
    }

    fn list<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Followup>, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[session_id, owner_id]) {
                return Ok(Vec::new());
            }
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLUMNS} FROM session_followups
                  WHERE session_id = $1::uuid AND owner_id = $2::uuid
                    AND status IN ('pending', 'dispatching', 'interrupted')
                  ORDER BY position"
            )))
            .bind(session_id)
            .bind(owner_id)
            .fetch_all(&self.0)
            .await
            .map_err(|e| err(&e))?;
            Ok(rows.iter().map(read).collect())
        })
    }

    fn hold<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Answer, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[id, owner_id]) {
                return Ok(Answer::Missing);
            }
            let held = sqlx::query(
                "UPDATE session_followups SET held_until = now() + make_interval(secs => $3), updated_at = now()
                  WHERE id = $1::uuid AND owner_id = $2::uuid AND status = 'pending'",
            )
            .bind(id)
            .bind(owner_id)
            .bind(HOLD_FOR.as_secs_f64())
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?;
            if held.rows_affected() > 0 {
                return Ok(Answer::Done);
            }
            Ok(match self.status(id, owner_id).await? {
                Some(FollowupStatus::Interrupted) => Answer::Missing,
                other => Answer::of(other),
            })
        })
    }

    fn release<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
        content: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Answer, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[id, owner_id]) {
                return Ok(Answer::Missing);
            }
            let saved = sqlx::query(
                "UPDATE session_followups
                    SET content = coalesce($3, content), held_until = NULL, updated_at = now()
                  WHERE id = $1::uuid AND owner_id = $2::uuid AND status = 'pending'",
            )
            .bind(id)
            .bind(owner_id)
            .bind(content)
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?;
            if saved.rows_affected() > 0 {
                return Ok(Answer::Done);
            }
            Ok(match self.status(id, owner_id).await? {
                Some(FollowupStatus::Interrupted) => Answer::Missing,
                other => Answer::of(other),
            })
        })
    }

    fn cancel<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<(Answer, Option<Followup>), StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[id, owner_id]) {
                return Ok((Answer::Missing, None));
            }
            let row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE session_followups SET status = 'cancelled', held_until = NULL, updated_at = now()
                  WHERE id = $1::uuid AND owner_id = $2::uuid AND status IN ('pending', 'interrupted')
                  RETURNING {COLUMNS}"
            )))
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&self.0)
            .await
            .map_err(|e| err(&e))?;
            match row {
                Some(r) => Ok((Answer::Done, Some(read(&r)))),
                None => Ok((Answer::of(self.status(id, owner_id).await?), None)),
            }
        })
    }

    fn reorder<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        ids: &'a [String],
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            if !uuid_ok(&[session_id, owner_id]) {
                return Ok(false);
            }
            let mut tx = self.0.begin().await.map_err(|e| err(&e))?;
            let rows = sqlx::query(
                "SELECT id::text, position FROM session_followups
                  WHERE session_id = $1::uuid AND owner_id = $2::uuid AND status = 'pending'
                  ORDER BY position FOR UPDATE",
            )
            .bind(session_id)
            .bind(owner_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            let current: Vec<(String, i64)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
            for (id, position) in reordered(&current, ids) {
                sqlx::query(
                    "UPDATE session_followups SET position = $2, updated_at = now() WHERE id = $1::uuid",
                )
                .bind(id)
                .bind(position)
                .execute(&mut *tx)
                .await
                .map_err(|e| err(&e))?;
            }
            tx.commit().await.map_err(|e| err(&e))?;
            Ok(!current.is_empty())
        })
    }

    fn recover(&self) -> BoxFuture<'_, Result<Recovered, StoreError>> {
        Box::pin(async move {
            let interrupted = sqlx::query(
                "UPDATE session_followups SET status = 'interrupted', held_until = NULL, updated_at = now()
                  WHERE status = 'dispatching'",
            )
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?
            .rows_affected();
            sqlx::query(
                "DELETE FROM session_followups
                  WHERE status IN ('dispatched', 'cancelled') AND updated_at < now() - interval '1 day'",
            )
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?;
            sqlx::query(
                "UPDATE session_followups SET held_until = NULL WHERE held_until IS NOT NULL",
            )
            .execute(&self.0)
            .await
            .map_err(|e| err(&e))?;
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLUMNS} FROM session_followups WHERE status = 'pending'
                  ORDER BY session_id, position"
            )))
            .fetch_all(&self.0)
            .await
            .map_err(|e| err(&e))?;
            Ok(Recovered {
                pending: rows.iter().map(read).collect(),
                interrupted,
            })
        })
    }
}

/// The new positions of a reorder: `ids` first (those that are pending),
/// then the rest in their order, on the positions the rows already have.
/// Only the rows whose position changes are returned.
fn reordered(current: &[(String, i64)], ids: &[String]) -> Vec<(String, i64)> {
    let mut order: Vec<&str> = Vec::with_capacity(current.len());
    for id in ids {
        if current.iter().any(|(c, _)| c == id) && !order.contains(&id.as_str()) {
            order.push(id);
        }
    }
    for (id, _) in current {
        if !order.contains(&id.as_str()) {
            order.push(id);
        }
    }
    order
        .into_iter()
        .zip(current.iter().map(|(_, p)| *p))
        .filter(|(id, p)| current.iter().any(|(c, q)| c == id && q != p))
        .map(|(id, p)| (id.to_owned(), p))
        .collect()
}

/// [`FollowupStore`] in memory, for tests and for a front without a
/// database.
#[derive(Debug, Default)]
pub struct MemFollowups(Mutex<MemState>);

#[derive(Debug, Default)]
struct MemState {
    rows: Vec<Followup>,
    next: u64,
    positions: HashMap<String, i64>,
    late: Option<Duration>,
}

impl MemFollowups {
    fn with<T>(&self, f: impl FnOnce(&mut MemState) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Every row, as stored.
    #[must_use]
    pub fn rows(&self) -> Vec<Followup> {
        self.with(|s| s.rows.clone())
    }

    /// The next list is read at once and handed over this much later (tests:
    /// a slow database).
    pub fn next_list_late(&self, late: Duration) {
        self.with(|s| s.late = Some(late));
    }

    /// Change a row in place (tests: a restart that left a row dispatching).
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Followup)) {
        self.with(|s| {
            if let Some(r) = s.rows.iter_mut().find(|r| r.id == id) {
                f(r);
            }
        });
    }
}

impl MemState {
    fn find(&mut self, id: &str, owner_id: &str) -> Option<&mut Followup> {
        self.rows
            .iter_mut()
            .find(|r| r.id == id && r.owner_id == owner_id)
    }

    fn answer(&mut self, id: &str, owner_id: &str) -> Answer {
        match self.find(id, owner_id).map(|r| r.status) {
            Some(FollowupStatus::Interrupted) => Answer::Missing,
            other => Answer::of(other),
        }
    }

    fn sorted(&self, session_id: &str, owner_id: &str, keep: &[FollowupStatus]) -> Vec<Followup> {
        let mut out: Vec<Followup> = self
            .rows
            .iter()
            .filter(|r| {
                r.session_id == session_id && r.owner_id == owner_id && keep.contains(&r.status)
            })
            .cloned()
            .collect();
        out.sort_by_key(|r| r.position);
        out
    }
}

fn ready<T: Send + 'static>(v: T) -> BoxFuture<'static, T> {
    Box::pin(std::future::ready(v))
}

impl FollowupStore for MemFollowups {
    fn add<'a>(&'a self, new: &'a NewFollowup) -> BoxFuture<'a, Result<Followup, StoreError>> {
        let row = self.with(|s| {
            s.next += 1;
            let position = s.positions.entry(new.session_id.clone()).or_insert(0);
            *position += 1;
            let row = Followup {
                id: format!("00000000-0000-4000-8000-{:012}", s.next),
                session_id: new.session_id.clone(),
                owner_id: new.owner_id.clone(),
                content: new.content.clone(),
                has_files: new.has_files,
                file_refs: new.file_refs.clone(),
                mode: new.mode.clone(),
                turn_id: new.turn_id.clone(),
                spoken: new.spoken,
                output_mode: new.output_mode.clone(),
                source: new.source.clone(),
                workspace_id: new.workspace_id.clone(),
                notify: new.notify,
                position: *position,
                status: FollowupStatus::Pending,
                held_until: None,
                created_at: Utc::now(),
            };
            s.rows.push(row.clone());
            row
        });
        ready(Ok(row))
    }

    fn add_at<'a>(
        &'a self,
        new: &'a NewFollowup,
        sent_at: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Followup, StoreError>> {
        let row = self.with(|s| {
            let at = s
                .rows
                .iter()
                .filter(|r| {
                    r.session_id == new.session_id
                        && r.status == FollowupStatus::Pending
                        && r.created_at > sent_at
                })
                .map(|r| r.position)
                .min();
            s.next += 1;
            let last = s.positions.entry(new.session_id.clone()).or_insert(0);
            *last += 1;
            let position = match at {
                Some(at) => {
                    for r in s
                        .rows
                        .iter_mut()
                        .filter(|r| r.session_id == new.session_id && r.position >= at)
                    {
                        r.position += 1;
                    }
                    at
                }
                None => *s.positions.get(&new.session_id).unwrap_or(&1),
            };
            let row = Followup {
                id: format!("00000000-0000-4000-8000-{:012}", s.next),
                session_id: new.session_id.clone(),
                owner_id: new.owner_id.clone(),
                content: new.content.clone(),
                has_files: new.has_files,
                file_refs: new.file_refs.clone(),
                mode: new.mode.clone(),
                turn_id: new.turn_id.clone(),
                spoken: new.spoken,
                output_mode: new.output_mode.clone(),
                source: new.source.clone(),
                workspace_id: new.workspace_id.clone(),
                notify: new.notify,
                position,
                status: FollowupStatus::Pending,
                held_until: None,
                created_at: sent_at,
            };
            s.rows.push(row.clone());
            row
        });
        ready(Ok(row))
    }

    fn claim_next<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        after: i64,
    ) -> BoxFuture<'a, Result<Claim, StoreError>> {
        let claim = self.with(|s| {
            let Some(head) = s
                .sorted(session_id, owner_id, &[FollowupStatus::Pending])
                .into_iter()
                .find(|r| r.position > after)
            else {
                return Claim::Empty;
            };
            if let Some(left) = head.held_until.and_then(|h| (h - Utc::now()).to_std().ok()) {
                return Claim::Held(left.min(HOLD_FOR));
            }
            let Some(row) = s.find(&head.id, owner_id) else {
                return Claim::Empty;
            };
            row.status = FollowupStatus::Dispatching;
            row.held_until = None;
            Claim::Row(Box::new(row.clone()))
        });
        ready(Ok(claim))
    }

    fn claim<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Result<Followup, Answer>, StoreError>> {
        let out = self.with(|s| match s.find(id, owner_id) {
            Some(r) if r.status == FollowupStatus::Pending => {
                r.status = FollowupStatus::Dispatching;
                r.held_until = None;
                Ok(r.clone())
            }
            _ => Err(s.answer(id, owner_id)),
        });
        ready(Ok(out))
    }

    fn claim_unheld<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Result<Followup, Answer>, StoreError>> {
        let out = self.with(|s| match s.find(id, owner_id) {
            Some(r)
                if r.status == FollowupStatus::Pending
                    && r.held_until.is_none_or(|h| h <= Utc::now()) =>
            {
                r.status = FollowupStatus::Dispatching;
                r.held_until = None;
                Ok(r.clone())
            }
            Some(r) if r.status == FollowupStatus::Pending => Err(Answer::Done),
            _ => Err(s.answer(id, owner_id)),
        });
        ready(Ok(out))
    }

    fn cancel_claimed<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Followup>, StoreError>> {
        let out = self.with(|s| {
            s.rows
                .iter_mut()
                .find(|r| r.id == id && r.status == FollowupStatus::Dispatching)
                .map(|r| {
                    r.status = FollowupStatus::Cancelled;
                    r.held_until = None;
                    r.clone()
                })
        });
        ready(Ok(out))
    }

    fn unclaim<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>> {
        self.with(|s| {
            if let Some(r) = s
                .rows
                .iter_mut()
                .find(|r| r.id == id && r.status == FollowupStatus::Dispatching)
            {
                r.status = FollowupStatus::Pending;
            }
        });
        ready(Ok(()))
    }

    fn dispatched<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>> {
        self.with(|s| {
            if let Some(r) = s
                .rows
                .iter_mut()
                .find(|r| r.id == id && r.status == FollowupStatus::Dispatching)
            {
                r.status = FollowupStatus::Dispatched;
            }
        });
        ready(Ok(()))
    }

    fn cancel_pending<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        up_to: i64,
    ) -> BoxFuture<'a, Result<Vec<Followup>, StoreError>> {
        let out = self.with(|s| {
            let mut pending = s.sorted(session_id, owner_id, &[FollowupStatus::Pending]);
            pending.retain(|r| r.position <= up_to);
            for p in &pending {
                if let Some(r) = s.find(&p.id, owner_id) {
                    r.status = FollowupStatus::Cancelled;
                    r.held_until = None;
                }
            }
            pending
                .into_iter()
                .map(|mut p| {
                    p.status = FollowupStatus::Cancelled;
                    p.held_until = None;
                    p
                })
                .collect()
        });
        ready(Ok(out))
    }

    fn list<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Followup>, StoreError>> {
        let out = self.with(|s| {
            s.sorted(
                session_id,
                owner_id,
                &[
                    FollowupStatus::Pending,
                    FollowupStatus::Dispatching,
                    FollowupStatus::Interrupted,
                ],
            )
        });
        let late = self.with(|s| s.late.take());
        Box::pin(async move {
            if let Some(late) = late {
                tokio::time::sleep(late).await;
            }
            Ok(out)
        })
    }

    fn hold<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<Answer, StoreError>> {
        let out = self.with(|s| match s.find(id, owner_id) {
            Some(r) if r.status == FollowupStatus::Pending => {
                r.held_until = chrono::Duration::from_std(HOLD_FOR)
                    .ok()
                    .map(|d| Utc::now() + d);
                Answer::Done
            }
            _ => s.answer(id, owner_id),
        });
        ready(Ok(out))
    }

    fn release<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
        content: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Answer, StoreError>> {
        let out = self.with(|s| match s.find(id, owner_id) {
            Some(r) if r.status == FollowupStatus::Pending => {
                if let Some(c) = content {
                    c.clone_into(&mut r.content);
                }
                r.held_until = None;
                Answer::Done
            }
            _ => s.answer(id, owner_id),
        });
        ready(Ok(out))
    }

    fn cancel<'a>(
        &'a self,
        id: &'a str,
        owner_id: &'a str,
    ) -> BoxFuture<'a, Result<(Answer, Option<Followup>), StoreError>> {
        let out = self.with(|s| match s.find(id, owner_id) {
            Some(r)
                if matches!(
                    r.status,
                    FollowupStatus::Pending | FollowupStatus::Interrupted
                ) =>
            {
                r.status = FollowupStatus::Cancelled;
                r.held_until = None;
                (Answer::Done, Some(r.clone()))
            }
            other => (Answer::of(other.map(|r| r.status)), None),
        });
        ready(Ok(out))
    }

    fn reorder<'a>(
        &'a self,
        session_id: &'a str,
        owner_id: &'a str,
        ids: &'a [String],
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        let out = self.with(|s| {
            let current: Vec<(String, i64)> = s
                .sorted(session_id, owner_id, &[FollowupStatus::Pending])
                .into_iter()
                .map(|r| (r.id, r.position))
                .collect();
            for (id, position) in reordered(&current, ids) {
                if let Some(r) = s.find(&id, owner_id) {
                    r.position = position;
                }
            }
            !current.is_empty()
        });
        ready(Ok(out))
    }

    fn recover(&self) -> BoxFuture<'_, Result<Recovered, StoreError>> {
        let out = self.with(|s| {
            let mut interrupted = 0;
            for r in &mut s.rows {
                r.held_until = None;
                if r.status == FollowupStatus::Dispatching {
                    r.status = FollowupStatus::Interrupted;
                    interrupted += 1;
                }
            }
            let mut pending: Vec<Followup> = s
                .rows
                .iter()
                .filter(|r| r.status == FollowupStatus::Pending)
                .cloned()
                .collect();
            pending.sort_by(|a, b| (&a.session_id, a.position).cmp(&(&b.session_id, b.position)));
            Recovered {
                pending,
                interrupted,
            }
        });
        ready(Ok(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[(String, i64)]) -> Vec<(&str, i64)> {
        v.iter().map(|(i, p)| (i.as_str(), *p)).collect()
    }

    #[test]
    fn a_reorder_keeps_the_positions_and_moves_the_rows() {
        let current = vec![
            ("a".to_owned(), 3),
            ("b".to_owned(), 5),
            ("c".to_owned(), 9),
        ];
        assert_eq!(
            ids(&reordered(&current, &["c".into()])),
            [("c", 3), ("a", 5), ("b", 9)]
        );
        assert_eq!(ids(&reordered(&current, &["a".into(), "b".into()])), []);
        // Unknown and repeated ids change nothing.
        assert_eq!(
            ids(&reordered(&current, &["x".into(), "b".into(), "b".into()])),
            [("b", 3), ("a", 5)]
        );
    }

    #[tokio::test]
    async fn an_unread_steer_goes_back_before_what_was_kept_after_it() {
        let store = MemFollowups::default();
        let new = |content: &str| NewFollowup {
            session_id: "s".into(),
            owner_id: "u".into(),
            content: content.into(),
            mode: "auto".into(),
            source: "webchat".into(),
            ..NewFollowup::default()
        };
        let before = store.add(&new("before")).await.unwrap();
        let sent_at = Utc::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let after = store.add(&new("after")).await.unwrap();
        let steer = store.add_at(&new("steer"), sent_at).await.unwrap();
        let rows = store.list("s", "u").await.unwrap();
        let order: Vec<_> = rows.iter().map(|r| r.content.as_str()).collect();
        assert_eq!(order, ["before", "steer", "after"]);
        assert_eq!(steer.created_at, sent_at);
        assert!(before.position < steer.position && steer.position < rows[2].position);
        assert_eq!(rows[2].id, after.id);
        // Nothing kept after it: at the end.
        let last = store.add_at(&new("late steer"), Utc::now()).await.unwrap();
        assert!(last.position > rows[2].position);
        // The next claim is the first in that order.
        let Claim::Row(first) = store.claim_next("s", "u", 0).await.unwrap() else {
            panic!("nothing claimed");
        };
        assert_eq!(first.content, "before");
    }

    #[tokio::test]
    async fn the_head_is_claimed_held_cancelled_and_recovered() {
        let store = MemFollowups::default();
        let new = |content: &str| NewFollowup {
            session_id: "s".into(),
            owner_id: "u".into(),
            content: content.into(),
            mode: "auto".into(),
            source: "webchat".into(),
            ..NewFollowup::default()
        };
        let a = store.add(&new("one")).await.unwrap();
        let b = store.add(&new("two")).await.unwrap();
        assert_eq!((a.position, b.position), (1, 2));
        // An edit holds the head; saving it releases it with the new text.
        assert_eq!(store.hold(&a.id, "u").await.unwrap(), Answer::Done);
        assert!(matches!(
            store.claim_next("s", "u", 0).await.unwrap(),
            Claim::Held(_)
        ));
        assert_eq!(store.hold(&a.id, "other").await.unwrap(), Answer::Missing);
        assert_eq!(
            store
                .release(&a.id, "u", Some("one, edited"))
                .await
                .unwrap(),
            Answer::Done
        );
        let Claim::Row(first) = store.claim_next("s", "u", 0).await.unwrap() else {
            panic!("claimed");
        };
        assert_eq!(first.content, "one, edited");
        // Too late to change once it went out.
        assert_eq!(
            store.release(&a.id, "u", Some("x")).await.unwrap(),
            Answer::Dispatched
        );
        assert_eq!(
            store.cancel(&a.id, "u").await.unwrap().0,
            Answer::Dispatched
        );
        // A restart now: the running one is interrupted, the waiting one kept.
        let recovered = store.recover().await.unwrap();
        assert_eq!(recovered.interrupted, 1);
        let pending: Vec<_> = recovered.pending.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(pending, [b.id.as_str()]);
        let listed = store.list("s", "u").await.unwrap();
        assert_eq!(
            listed.iter().map(|r| r.status).collect::<Vec<_>>(),
            [FollowupStatus::Interrupted, FollowupStatus::Pending]
        );
        // `/stop` cancels what waits, not what was interrupted.
        let dropped = store.cancel_pending("s", "u", i64::MAX).await.unwrap();
        assert_eq!(dropped.len(), 1);
        assert_eq!(store.claim_next("s", "u", 0).await.unwrap(), Claim::Empty);
        assert_eq!(store.cancel(&a.id, "u").await.unwrap().0, Answer::Done);
        assert!(store.list("s", "u").await.unwrap().is_empty());
    }
}
