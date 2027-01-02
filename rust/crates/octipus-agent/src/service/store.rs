//! What the agent service reads and writes of sessions and messages
//! (`sessionRepository` / `messageRepository` / the cost tracker's session
//! stats), behind a trait so the service runs on Postgres or on a test
//! store.

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use super::replace::Replaced;
use crate::runner::ModelCall;

/// The session columns a turn reads.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    /// `chat`, `room` or `automation`.
    pub kind: String,
    pub title: Option<String>,
    pub token_count: i64,
    pub context: Value,
    pub metadata: Value,
}

impl SessionRow {
    /// `sessionGeneration(context)`: the conversation's clear generation.
    #[must_use]
    pub fn generation(&self) -> String {
        generation_of(&self.context)
    }
}

/// `sessionGeneration(context)`.
#[must_use]
pub fn generation_of(context: &Value) -> String {
    ["conversationGeneration", "clearedAt"]
        .iter()
        .find_map(|k| context.get(*k).and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// Whether the part `generation` of a conversation without kept workspace
/// instructions began before they were kept, thus without any: it has sent a
/// prompt. Its next turn keeps the current ones otherwise.
#[must_use]
pub fn began_without_instructions(context: &Value, generation: &str) -> bool {
    context
        .pointer("/staticPrompt/generation")
        .and_then(Value::as_str)
        == Some(generation)
}

/// A message row to insert.
#[derive(Debug, Clone, PartialEq)]
pub struct NewMessage {
    pub session_id: String,
    /// `user` or `assistant`.
    pub role: &'static str,
    pub content: String,
    pub agent_id: Option<String>,
    /// An object; `{}` when the row has none.
    pub metadata: Value,
}

/// A stored message: its id and `created_at` (ISO, milliseconds, `Z`), the
/// cursor a native conversation snapshot acknowledges.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MessageCursor {
    pub id: String,
    pub created_at: String,
}

/// `costTracker.getSessionStats`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SessionStats {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_cost: f64,
    pub request_count: i64,
}

/// Who a turn's model calls are billed to (Node's provider usage context).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageContext {
    pub user_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub workspace_id: Option<String>,
    /// `model_config.name` (`cost_log.model_name`).
    pub model_name: String,
    pub provider: String,
    /// A private turn (Companion's): its rows stay out of the chat.
    pub hidden: bool,
}

/// A store call failed.
pub type StoreError = String;

/// The session and message persistence of a turn.
pub trait ChatStore: Send + Sync {
    /// `sessionRepository.findById`.
    fn session<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<SessionRow>, StoreError>>;
    /// `sessionRepository.update(id, { title })`.
    fn set_title<'a>(
        &'a self,
        id: &'a str,
        title: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// `messageRepository.create` (no generation) or `createForGeneration`:
    /// with a generation, the row is written only while the session is still
    /// in it, with `metadata.sessionGeneration`; `None` when it moved on.
    fn create_message<'a>(
        &'a self,
        message: NewMessage,
        generation: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MessageCursor>, StoreError>>;
    /// May the user's message `message_id` be replaced?
    ///
    /// # Errors
    /// Why not, for the user.
    fn check_replaceable<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async { Err("This store cannot replace messages.".to_owned()) })
    }
    /// Take the user's message `message_id` and everything after it out of
    /// the conversation (`replace.rs`), for the message sent in its place.
    ///
    /// # Errors
    /// Why not, for the user; nothing has changed then.
    fn replace_from<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> BoxFuture<'a, Result<Replaced, StoreError>> {
        Box::pin(async { Err("This store cannot replace messages.".to_owned()) })
    }
    /// Take one user message out of the conversation, as a replaced one is
    /// (hidden, not deleted): a steer the run never read, which is queued
    /// again to run as its own message (steering v2, S8). False: this store
    /// cannot, or the message is not the session's.
    ///
    /// # Errors
    /// The store failed; nothing has changed then.
    fn take_out_message<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }
    /// `sessionRepository.patchContextIfGeneration`: merge `patch` into the
    /// session's `context` while it is still in `generation`; a
    /// `nativeConversation` key goes to its own column. `false` when the
    /// session moved on (or is gone).
    fn patch_context_if_generation<'a>(
        &'a self,
        id: &'a str,
        generation: &'a str,
        patch: serde_json::Map<String, Value>,
    ) -> BoxFuture<'a, Result<bool, StoreError>>;
    /// `sessionRepository.incrementMessageCount(id, tokenDelta)`.
    fn increment_message_count<'a>(
        &'a self,
        id: &'a str,
        token_delta: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// `costTracker.getSessionStats`.
    fn session_stats<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<SessionStats, StoreError>>;
    /// `recordProviderUsage`: the call's `cost_log` row.
    fn log_usage<'a>(
        &'a self,
        ctx: &'a UsageContext,
        call: &'a ModelCall,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
    /// `messageRepository.create` of a tool result: role `tool`, the call
    /// id and tool name, no message-count increment. A failed call's error
    /// text is marked `metadata.isError` (the text alone does not say so).
    fn log_tool_message<'a>(
        &'a self,
        _ctx: &'a UsageContext,
        _tool_call_id: String,
        _tool_name: String,
        _result: Result<String, String>,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The loop's [`crate::ToolSink`] over `store`: each tool result becomes a
/// `tool` row of `ctx`'s session and agent.
#[must_use]
pub fn tool_sink(store: std::sync::Arc<dyn ChatStore>, ctx: UsageContext) -> crate::ToolSink {
    std::sync::Arc::new(move |id, name, result| {
        let (store, ctx) = (std::sync::Arc::clone(&store), ctx.clone());
        Box::pin(async move {
            // A database outage must not fail the turn (Node's would); the
            // agent is told, without the payload that caused it (#18).
            match store.log_tool_message(&ctx, id, name, result).await {
                Ok(()) => None,
                Err(err) => {
                    tracing::error!(%err, "Tool message persistence failed");
                    Some("tool message persistence failed".to_owned())
                }
            }
        })
    })
}

/// The `cost_log` metadata `recordProviderUsage` adds to the cost tracker's.
#[must_use]
pub fn usage_metadata(ctx: &UsageContext, call: &ModelCall) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("iteration".into(), json!(call.iteration));
    m.insert("provider".into(), json!(ctx.provider));
    m.insert("actualModel".into(), json!(call.model));
    m.insert("requestId".into(), json!(call.request_id));
    if let Some(upstream) = &call.usage.served_by {
        m.insert("servedBy".into(), json!(upstream));
    }
    m.insert("reasoningTokens".into(), json!(call.usage.reasoning_tokens));
    // A completed loop call; only an aborted stream is incomplete.
    m.insert("incomplete".into(), json!(false));
    m.insert("unattributed".into(), json!(false));
    m
}

/// [`ChatStore`] on the Node schema.
#[derive(Debug, Clone)]
pub struct PgChatStore(pub PgPool);

fn err(e: &sqlx::Error) -> StoreError {
    e.to_string()
}

impl ChatStore for PgChatStore {
    fn session<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<SessionRow>, StoreError>> {
        Box::pin(async move {
            // A non-UUID id is not a stored session (channel-style ids).
            if uuid::Uuid::parse_str(id).is_err() {
                return Ok(None);
            }
            let row = sqlx::query(
                "SELECT id::text, user_id::text, workspace_id::text, kind, title, token_count::int8,
                        coalesce(context, '{}'::jsonb)::text, coalesce(metadata, '{}'::jsonb)::text
                   FROM sessions s WHERE id = $1::uuid
                    AND NOT EXISTS (SELECT 1 FROM workspaces w WHERE w.id = s.workspace_id AND w.kind = 'deleting')",
            )
            .bind(id)
            .fetch_optional(&self.0)
            .await
            .map_err(|e| err(&e))?;
            let json = |t: String| serde_json::from_str(&t).unwrap_or(Value::Null);
            Ok(row.map(|r| SessionRow {
                id: r.get(0),
                user_id: r.get(1),
                workspace_id: r.get(2),
                kind: r.get(3),
                title: r.get(4),
                token_count: r.get(5),
                context: json(r.get(6)),
                metadata: json(r.get(7)),
            }))
        })
    }

    fn set_title<'a>(
        &'a self,
        id: &'a str,
        title: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query("UPDATE sessions SET title = $2, updated_at = now() WHERE id = $1::uuid")
                .bind(id)
                .bind(title)
                .execute(&self.0)
                .await
                .map(drop)
                .map_err(|e| err(&e))
        })
    }

    fn create_message<'a>(
        &'a self,
        message: NewMessage,
        generation: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<MessageCursor>, StoreError>> {
        Box::pin(async move {
            const INSERT: &str =
                "INSERT INTO messages (session_id, role, content, agent_id, metadata, created_at)
                 VALUES ($1::uuid, $2::message_role, $3, $4, $5::jsonb, now())
                 RETURNING id::text, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')";
            let cursor = |(id, created_at): (String, String)| MessageCursor { id, created_at };
            let mut metadata = message.metadata;
            let Some(generation) = generation else {
                let row: (String, String) = sqlx::query_as(INSERT)
                    .bind(&message.session_id)
                    .bind(message.role)
                    .bind(crate::text::storable(&message.content).as_ref())
                    .bind(&message.agent_id)
                    .bind(crate::text::storable_json(&metadata))
                    .fetch_one(&self.0)
                    .await
                    .map_err(|e| err(&e))?;
                return Ok(Some(cursor(row)));
            };
            let mut tx = self.0.begin().await.map_err(|e| err(&e))?;
            let context: Option<String> = sqlx::query_scalar(
                "SELECT coalesce(context, '{}'::jsonb)::text FROM sessions WHERE id = $1::uuid FOR UPDATE",
            )
            .bind(&message.session_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            let context = context.map(|c| serde_json::from_str(&c).unwrap_or(Value::Null));
            if context.is_none_or(|c| generation_of(&c) != generation) {
                return Ok(None);
            }
            if let Value::Object(m) = &mut metadata {
                m.insert("sessionGeneration".into(), json!(generation));
            }
            let row: (String, String) = sqlx::query_as(INSERT)
                .bind(&message.session_id)
                .bind(message.role)
                .bind(crate::text::storable(&message.content).as_ref())
                .bind(&message.agent_id)
                .bind(crate::text::storable_json(&metadata))
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| err(&e))?;
            tx.commit().await.map_err(|e| err(&e))?;
            Ok(Some(cursor(row)))
        })
    }

    fn check_replaceable<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(super::replace::check(&self.0, session_id, message_id))
    }

    fn replace_from<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> BoxFuture<'a, Result<Replaced, StoreError>> {
        Box::pin(super::replace::replace(&self.0, session_id, message_id))
    }

    fn take_out_message<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut tx = self.0.begin().await.map_err(|e| err(&e))?;
            let hidden = sqlx::query(
                "UPDATE messages
                    SET metadata = coalesce(metadata, '{}'::jsonb)
                        || jsonb_build_object('visibility', 'internal', 'requeuedAt', to_jsonb(now()))
                  WHERE id = $2::uuid AND session_id = $1::uuid AND role = 'user'
                    AND coalesce(metadata->>'visibility', 'visible') <> 'internal'
                  RETURNING id",
            )
            .bind(session_id)
            .bind(message_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| err(&e))?;
            if hidden.is_some() {
                sqlx::query(
                    "UPDATE sessions SET message_count = greatest(message_count - 1, 0), updated_at = now()
                      WHERE id = $1::uuid",
                )
                .bind(session_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| err(&e))?;
            }
            tx.commit().await.map_err(|e| err(&e))?;
            Ok(hidden.is_some())
        })
    }

    fn patch_context_if_generation<'a>(
        &'a self,
        id: &'a str,
        generation: &'a str,
        mut patch: serde_json::Map<String, Value>,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            // The snapshot goes to its own column in the same statement, so the
            // generation guard covers both; a legacy copy in `context` is dropped.
            let snapshot = patch.remove("nativeConversation");
            let sql = if snapshot.is_some() {
                "UPDATE sessions SET context = (coalesce(context, '{}'::jsonb) - 'nativeConversation') || $3::jsonb,
                        native_conversation = $4::jsonb, updated_at = now()
                  WHERE id = $1::uuid
                    AND coalesce(context->>'conversationGeneration', context->>'clearedAt', '') = $2
                  RETURNING id"
            } else {
                "UPDATE sessions SET context = coalesce(context, '{}'::jsonb) || $3::jsonb, updated_at = now()
                  WHERE id = $1::uuid
                    AND coalesce(context->>'conversationGeneration', context->>'clearedAt', '') = $2
                  RETURNING id"
            };
            let mut query = sqlx::query(sql)
                .bind(id)
                .bind(generation)
                .bind(Value::Object(patch).to_string());
            if let Some(snapshot) = snapshot {
                query = query.bind(snapshot.to_string());
            }
            let updated = query.fetch_optional(&self.0).await.map_err(|e| err(&e))?;
            Ok(updated.is_some())
        })
    }

    fn increment_message_count<'a>(
        &'a self,
        id: &'a str,
        token_delta: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query(
                "UPDATE sessions SET message_count = message_count + 1, token_count = token_count + $2,
                        updated_at = now() WHERE id = $1::uuid",
            )
            .bind(id)
            .bind(i32::try_from(token_delta).unwrap_or(i32::MAX))
            .execute(&self.0)
            .await
            .map(drop)
            .map_err(|e| err(&e))
        })
    }

    fn session_stats<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<SessionStats, StoreError>> {
        Box::pin(async move {
            let r = sqlx::query(
                "SELECT coalesce(sum(input_tokens), 0)::int8, coalesce(sum(output_tokens), 0)::int8,
                        coalesce(sum(total_cost), 0)::float8, count(*)::int8
                   FROM cost_log WHERE session_id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&self.0)
            .await
            .map_err(|e| err(&e))?;
            Ok(SessionStats {
                input_tokens: r.get(0),
                output_tokens: r.get(1),
                total_cost: r.get(2),
                request_count: r.get(3),
            })
        })
    }

    fn log_tool_message<'a>(
        &'a self,
        ctx: &'a UsageContext,
        tool_call_id: String,
        tool_name: String,
        result: Result<String, String>,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut metadata = serde_json::json!({});
            if ctx.hidden {
                metadata["visibility"] = "internal".into();
            }
            let content = result.unwrap_or_else(|e| {
                metadata["isError"] = true.into();
                e
            });
            sqlx::query(
                "INSERT INTO messages (session_id, role, content, tool_call_id, tool_name, agent_id, metadata)
                 VALUES ($1::uuid, 'tool', $2, $3, $4, $5, $6::jsonb)",
            )
            .bind(&ctx.session_id)
            .bind(crate::text::storable(&content).as_ref())
            .bind(tool_call_id)
            .bind(tool_name)
            .bind(&ctx.agent_id)
            .bind(metadata.to_string())
            .execute(&self.0)
            .await
            .map(drop)
            .map_err(|e| err(&e))
        })
    }

    fn log_usage<'a>(
        &'a self,
        ctx: &'a UsageContext,
        call: &'a ModelCall,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let u = &call.usage;
            octipus_models::registry::ModelRegistry::new(self.0.clone())
                .log_usage_with_cost(
                    &octipus_models::registry::UsageCall {
                        user_id: &ctx.user_id,
                        model_name: &ctx.model_name,
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        provider: Some(&ctx.provider),
                        lookup_by_model_id: false,
                    },
                    octipus_models::UsageOptions {
                        session_id: Some(ctx.session_id.clone()),
                        agent_id: Some(ctx.agent_id.clone()),
                        request_type: Some("chat".into()),
                        metadata: Some(usage_metadata(ctx, call)),
                        cached_input_tokens: u.cache_read_tokens,
                        cache_creation_tokens: Some(u.cache_creation_tokens),
                        reported_cost: u.reported_cost.map(|c| json!(c)),
                        usage_available: Some(u.available),
                        workspace_id: ctx.workspace_id.clone(),
                        // ponytail: own funding only; sponsored turns (coworking §9.1) come with their item.
                        funding: Some(octipus_models::Funding::Own),
                    },
                )
                .await
                .map(drop)
                .map_err(|e| err(&e))
        })
    }
}
