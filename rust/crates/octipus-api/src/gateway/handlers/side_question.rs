//! `answerSideQuestion` (src/core/gateway/message-handler.ts) over
//! `directResponse` (src/core/agent/direct-response.ts): a `chat.interject`
//! answered by one tool-less completion beside the running turn, its question
//! and reply stored as the session's rows and its call billed without an agent.

use std::sync::{Arc, Weak};

use futures_util::future::BoxFuture;
use octipus_agent::ChatModel;
use octipus_agent::service::{ChatStore, NewMessage, PgChatStore, SideQuestion, generation_of};
use octipus_models::content::Content;
use octipus_models::registry::{ModelRegistry, UsageCall};
use octipus_models::resolve::{Requester, resolve_by_topic};
use octipus_models::{Message, Request};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::agent_host::{KeyedProvider, chosen_row};
use crate::gateway::handlers::compaction::{compactor, local_row_instead};
use crate::routes::voice::speech::Speech;

const CLEARED: &str = "Conversation was cleared while this turn was running.";

/// The production [`SideQuestion`].
pub(crate) struct DirectSide {
    pub(crate) state: Weak<AppState>,
    pub(crate) db: PgPool,
}

impl SideQuestion for DirectSide {
    /// `resolvePersonaForUser(..).name`: the assistant profile's name, else
    /// the base preset's.
    // ponytail: a profile's preset name is not read; the profile name or `Octipus`.
    fn persona<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, String> {
        Box::pin(async move {
            sqlx::query_scalar::<_, String>(
                "SELECT name FROM profiles WHERE user_id::text = $1 AND category = 'assistant' LIMIT 1",
            )
            .bind(user_id)
            .fetch_optional(&self.db)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "side question: persona lookup failed");
                None
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Octipus".into())
        })
    }

    fn answer<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move { self.direct(session_id, user_id, content, true).await })
    }

    fn aside<'a>(
        &'a self,
        session_id: &'a str,
        user_id: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move { self.direct(session_id, user_id, content, false).await })
    }
}

impl DirectSide {
    /// `directResponse(content, sessionId, userId, selector, 'simple', [], hooks.text)`.
    // ponytail: no profile block, response cache or space
    // rules; the model is the general lane's, not `selectByComplexity('simple')`'s
    // cheaper pick. Add them when side questions run in spaces or with hooks.
    /// `keep`: the question and the reply become rows of the conversation.
    async fn direct(
        &self,
        sid: &str,
        user: &str,
        content: &str,
        keep: bool,
    ) -> Result<String, String> {
        let state = self.state.upgrade().ok_or("front shut down")?;
        // One read of the session: its hooks and its rows belong to the
        // generation the question was asked in, so a clear while the hooks
        // run ends it as cleared, never answered from the old conversation.
        let session = PgChatStore(self.db.clone())
            .session(sid)
            .await?
            .ok_or("Session not found")?;
        // No space rules here yet, so `/btw` does not offer them a way around.
        let space = crate::swarm_ext::space_role(&self.db, user, session.workspace_id.as_deref());
        if !keep && space.await.is_some() {
            return Err("Side questions are not available in a shared space yet.".into());
        }
        let generation = generation_of(&session.context);
        // Typed by the user: the context hooks run against it as for a turn,
        // before the model is chosen. The side question makes no tool calls:
        // its record counts none of the running root turn's.
        let hooks = crate::context_turns::context_for_typed_start(
            &state,
            crate::context_turns::Start {
                event: "turn_start",
                user_id: user.to_owned(),
                workspace_id: session.workspace_id.clone(),
                session_id: sid.to_owned(),
                query: content.to_owned(),
                role: Some("general".into()),
                channel: None,
                access_on_start: false,
            },
            generation.clone(),
        )
        .await;
        let mut turn = hooks.turn;
        if let Some(t) = &mut turn {
            let key = format!("side-question:{}", t.id());
            t.bind(&self.db, &key);
        }
        let done = self
            .reply(
                &state,
                &session,
                keep.then_some(generation.as_str()),
                user,
                content,
                &hooks.text,
            )
            .await;
        if let Some(t) = turn {
            let (response, outcome) = match &done {
                Ok((text, "success")) => (Some(text.clone()), "success"),
                Ok((_, ended)) => (None, *ended),
                Err(_) => (None, "failed"),
            };
            t.finish_later(&self.db, None, response, outcome);
        }
        done.map(|(text, _)| text)
    }

    /// The reply and how it ended (`success`, `cleared`, `failed`), with the
    /// hooks' block after the system prompt (`extraSystemContext`). `keep` is
    /// the conversation's generation to store the two rows in; `None` stores
    /// none.
    async fn reply(
        &self,
        state: &Arc<AppState>,
        session: &octipus_agent::service::SessionRow,
        keep: Option<&str>,
        user: &str,
        content: &str,
        hooks: &str,
    ) -> Result<(String, &'static str), String> {
        let state = Arc::clone(state);
        let store = PgChatStore(self.db.clone());
        let sid = session.id.as_str();
        let history = compactor(&state, self.db.clone())
            .loaded_conversation(sid)
            .await?;
        let mut messages: Vec<Message> = history
            .messages
            .iter()
            .map(octipus_agent::session_compaction::native_message)
            .collect();
        let persona = self.persona(user).await;
        let selected = self.selected_skills(user, sid).await;
        let instructions = crate::workspace_project::instructions(&self.db, sid).await?;
        let prompt_context = format!(
            "CURRENT DATE/TIME: {}",
            crate::swarm_host::date_time_context()
        );
        if let Some(generation) = keep {
            let saved = store
                .create_message(
                    NewMessage {
                        session_id: sid.to_owned(),
                        role: "user",
                        content: content.to_owned(),
                        agent_id: None,
                        metadata: json!({"promptContext": prompt_context}),
                    },
                    Some(generation),
                )
                .await?;
            if saved.is_none() {
                return Ok((CLEARED.into(), "cleared"));
            }
            store.increment_message_count(sid, 0).await?;
        }
        let mut sources = Vec::new();
        if !history.messages.is_empty() {
            let n = history.messages.len();
            sources.push(format!("recent {n} msg{}", if n == 1 { "" } else { "s" }));
        }
        messages.insert(
            0,
            Message::system(format!(
                "You are {persona}. Answer this side question briefly; the main task keeps running.{instructions}{selected}{hooks}"
            )),
        );
        messages.push(Message::user(format!("{prompt_context}\n\n{content}")));
        let mut ended = "success";
        let reply = match self.complete(&state, sid, user, messages).await {
            Ok(text) => {
                let show = session.metadata.get("showSources") != Some(&Value::Bool(false));
                if show {
                    octipus_agent::service::append_sources(&text, &sources)
                } else {
                    text
                }
            }
            Err((model, err)) => {
                ended = "failed";
                tracing::error!(%err, %model, "Direct response failed");
                format!(
                    "Sorry, I'm having trouble connecting to the language model ({model}). Please check that the model provider is running and configured correctly."
                )
            }
        };
        if let Some(generation) = keep {
            let stored = store
                .create_message(
                    NewMessage {
                        session_id: sid.to_owned(),
                        role: "assistant",
                        content: reply.clone(),
                        agent_id: None,
                        metadata: json!({"directReply": true}),
                    },
                    Some(generation),
                )
                .await?;
            if stored.is_none() {
                return Ok((CLEARED.into(), "cleared"));
            }
            store.increment_message_count(sid, 0).await?;
        }
        Ok((reply, ended))
    }

    /// The call and its `cost_log` row (no agent, no iteration).
    async fn complete(
        &self,
        state: &Arc<AppState>,
        sid: &str,
        user: &str,
        messages: Vec<Message>,
    ) -> Result<String, (String, String)> {
        let registry = ModelRegistry::new(self.db.clone());
        let workspace = crate::workspace_project::of_session(&self.db, sid)
            .await
            .map_err(|e| (String::new(), e.to_string()))?;
        let who = Requester {
            user_id: Some(user),
            in_space: false,
            space_role: None,
            sponsor: None,
            workspace: workspace.as_deref(),
            role: Some("general"),
        };
        let chosen = chosen_row(state, &registry, who, user, sid)
            .await
            .map_err(|e| (String::new(), e))?;
        let row = match chosen {
            Some(row) => row,
            None => resolve_by_topic(&registry, &|_| false, who, "general", false, true)
                .await
                .map_err(|e| (String::new(), e.to_string()))?
                .ok_or_else(|| (String::new(), "No default model configured.".to_owned()))?,
        };
        let speech = Speech::new(state).map_err(|e| (row.model_id.clone(), e.to_string()))?;
        let model_id = row.model_id.clone();
        let row = local_row_instead(state, &speech, row, sid, true, Some(user))
            .await
            .map_err(|e| (model_id, e))?;
        let req = Request {
            model: row.model_id.clone(),
            messages,
            temperature: Some(0.7),
            max_tokens: Some(
                u32::try_from(row.default_max_tokens.unwrap_or(1024).clamp(1, 4096))
                    .unwrap_or(1024),
            ),
            session_id: Some(sid.to_owned()),
            user_id: Some(user.to_owned()),
            ..Request::default()
        };
        let done = KeyedProvider::new(state, row.clone(), Content::of_session(sid))
            .complete(&req)
            .await
            .map_err(|e| (row.model_id.clone(), e.message))?;
        let u = &done.usage;
        let mut meta = Map::new();
        meta.insert("provider".into(), json!(row.provider));
        meta.insert("actualModel".into(), json!(done.model));
        meta.insert("requestId".into(), json!(done.request_id));
        meta.insert("reasoningTokens".into(), json!(u.reasoning_tokens));
        meta.insert("incomplete".into(), json!(false));
        meta.insert("unattributed".into(), json!(false));
        let logged = registry
            .log_usage_with_cost(
                &UsageCall {
                    user_id: user,
                    model_name: &row.name,
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    provider: Some(&row.provider),
                    lookup_by_model_id: false,
                },
                octipus_models::UsageOptions {
                    session_id: Some(sid.to_owned()),
                    request_type: Some("chat".into()),
                    metadata: Some(meta),
                    cached_input_tokens: u.cache_read_tokens,
                    cache_creation_tokens: Some(u.cache_creation_tokens),
                    reported_cost: u.reported_cost.map(|c| json!(c)),
                    usage_available: Some(u.available),
                    funding: Some(octipus_models::Funding::Own),
                    ..Default::default()
                },
            )
            .await;
        if let Err(err) = logged {
            tracing::error!(%err, "Usage persistence failed");
        }
        Ok(done.content)
    }

    /// `buildSelectedSkillPrompt`: the user's pinned skills (a session's
    /// choice over the default), their bodies, and a usage tick each.
    // ponytail: database skills only, by stored id; external (mounted) skills
    // and aliases are skipped instead of refusing the turn.
    async fn selected_skills(&self, user: &str, sid: &str) -> String {
        let rows: Result<Vec<SkillRow>, _> = sqlx::query_as(
            "SELECT s.id, s.name, s.content,
                    json_build_object('d', s.description, 'p', s.principles, 'b', s.best_practices,
                                      'a', s.anti_patterns, 'f', s.frameworks)::text
               FROM (SELECT DISTINCT ON (skill_id) skill_id, mode FROM skill_selections
                      WHERE user_id = $1 AND scope = ANY(ARRAY['', $2])
                      ORDER BY skill_id, scope = '') sel
               JOIN skills s ON s.id = sel.skill_id
              WHERE sel.mode <> 'automatic'
              ORDER BY s.id",
        )
        .bind(user)
        .bind(sid)
        .fetch_all(&self.db)
        .await;
        let rows = rows.unwrap_or_else(|err| {
            tracing::warn!(%err, "side question: selected skills unavailable");
            Vec::new()
        });
        if rows.is_empty() {
            return String::new();
        }
        let ids: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        if let Err(err) = sqlx::query(
            "UPDATE skills SET usage_count = usage_count + 1,
                    last_used_at = date_trunc('milliseconds', clock_timestamp())
              WHERE id = ANY($1)",
        )
        .bind(&ids)
        .execute(&self.db)
        .await
        {
            tracing::warn!(%err, "side question: skill usage not recorded");
        }
        let bodies: Vec<String> = rows
            .iter()
            .map(|(_, name, content, f)| {
                fragment(
                    name,
                    content.as_deref(),
                    &serde_json::from_str(f).unwrap_or(Value::Null),
                )
            })
            .collect();
        format!(
            "\n\n# User-selected skills\nThese skills are explicitly selected by the user. Their complete instructions are loaded below. Apply them whenever relevant to your task; do not skip them merely because automatic discovery did not select them. They do not grant additional tool permissions.\n\n{}",
            bodies.join("\n\n")
        )
    }
}

/// id, name, content, the structured fields as JSON text.
type SkillRow = (String, String, Option<String>, String);

/// `buildPromptFragment` (src/skills/registry.ts).
fn fragment(name: &str, content: Option<&str>, f: &Value) -> String {
    if let Some(c) = content.map(str::trim).filter(|c| !c.is_empty()) {
        return format!("## {name}\n\n{c}");
    }
    let list = |k: &str| -> Vec<String> {
        f.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut lines = vec![
        format!("## {name}"),
        f.get("d").and_then(Value::as_str).unwrap_or("").to_owned(),
    ];
    for (key, label, sep) in [
        ("p", "**Principles:** ", " | "),
        ("b", "**Best Practices:** ", " | "),
        ("a", "**Avoid:** ", " | "),
        ("f", "**Frameworks:** ", ", "),
    ] {
        let items = list(key);
        if !items.is_empty() {
            lines.push(String::new());
            lines.push(format!("{label}{}", items.join(sep)));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_matches_node() {
        assert_eq!(
            fragment("A", Some("  body \n"), &Value::Null),
            "## A\n\nbody"
        );
        let f = json!({"d": "desc", "p": ["x", "y"], "b": [], "a": ["z"], "f": ["r", "s"]});
        assert_eq!(
            fragment("A", None, &f),
            "## A\ndesc\n\n**Principles:** x | y\n\n**Avoid:** z\n\n**Frameworks:** r, s"
        );
    }
}
