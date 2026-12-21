//! The summary model of session compaction (`compactionModel` in
//! src/core/agent/session-compaction.ts): the default registry row, or the
//! first local row that serves text while the session holds content at the
//! protection level that stays local (`localRowInstead(…, 'text',
//! PSEUDONYMIZED)`), with its provider.

use std::sync::{Arc, Weak};

use futures_util::future::BoxFuture;
use octipus_agent::session_compaction::{SessionCompactor, SummaryModel, SummaryModels};
use octipus_models::registry::ModelConfigRow;
use serde_json::Value;

use crate::AppState;
use crate::routes::voice::engines::LEVEL_LABELS;
use crate::routes::voice::speech::{Speech, runs_locally};

/// [`SummaryModels`] over the front's registry, vault and settings.
pub(crate) struct Models(pub(crate) Weak<AppState>);

/// The session compactor of the front.
pub(crate) fn compactor(state: &Arc<AppState>, db: sqlx::PgPool) -> SessionCompactor {
    SessionCompactor::new(db, Arc::new(Models(Arc::downgrade(state))))
}

/// `/ocr|embed|whisper|tts\b|-tts|kokoro|piper|transcribe/i` over a model id.
fn media_model_id(id: &str) -> bool {
    let id = id.to_lowercase();
    let tts_word = id.match_indices("tts").any(|(i, _)| {
        !id[i + 3..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    });
    tts_word
        || [
            "ocr",
            "embed",
            "whisper",
            "-tts",
            "kokoro",
            "piper",
            "transcribe",
        ]
        .iter()
        .any(|m| id.contains(m))
}

/// `serves(row, 'text')`: enabled, not an embedding or media model, bound to
/// no lane or to a text one (`canServeText`).
fn serves_text(row: &ModelConfigRow) -> bool {
    if !row.is_enabled || media_model_id(&row.model_id) {
        return false;
    }
    let topics: Vec<String> = row
        .topics
        .iter()
        .flatten()
        .cloned()
        .chain(
            row.topic_roles
                .as_object()
                .into_iter()
                .flat_map(|o| o.keys().cloned()),
        )
        .collect();
    // ponytail: an unknown topic counts as a text lane (`topicKind`'s
    // default); Node does not count it.
    topics.is_empty()
        || topics.iter().any(|t| {
            matches!(
                octipus_models::resolve::topic_kind(t),
                "text" | "background"
            )
        })
}

/// `serves(row, 'tools')`: a text row that calls tools and is no reasoner.
fn serves_tools(row: &ModelConfigRow) -> bool {
    serves_text(row)
        && row.supports_tools
        && !row.model_id.contains("reasoner")
        && !row.model_id.contains("thinking")
}

/// `localRowInstead(row, sessionId, tools ? 'tools' : 'text', …, PSEUDONYMIZED)`.
pub(crate) async fn local_row_instead(
    state: &AppState,
    sp: &Speech<'_>,
    row: ModelConfigRow,
    session_id: &str,
    tools: bool,
    user: Option<&str>,
) -> Result<ModelConfigRow, String> {
    let settings = crate::routes::settings::ctx(state)
        .await
        .map_err(|e| e.to_string())?;
    let modules = settings
        .get("modules.enabled")
        .await
        .map_err(|e| e.to_string())?;
    if !modules
        .as_array()
        .is_some_and(|m| m.iter().any(|v| v.as_str() == Some("protection")))
    {
        return Ok(row);
    }
    // `carriedLevel`: the session's own level; one that cannot be read is 4.
    let level: i64 = if crate::pipeline::workspace::is_uuid(session_id) {
        sqlx::query_scalar::<_, Option<i16>>(
            "SELECT protection_level FROM sessions WHERE id = $1::uuid",
        )
        .bind(session_id)
        .fetch_optional(sp.db)
        .await
        .map_or(Some(4), |l| l.flatten().map(i64::from).or(Some(1)))
        .unwrap_or(1)
        .max(1)
    } else {
        4
    };
    // A pseudonymized completion: level 3 may go out where the owner allows it.
    let remote_at_3 = settings
        .get("protection.remoteAtLevel3")
        .await
        .is_ok_and(|v| v == Value::Bool(true));
    let local_from = if remote_at_3 { 4 } else { 3 };
    if level < local_from || runs_locally(&row) {
        return Ok(row);
    }
    // `modelCandidates(requester)`: install access is checked before any
    // fallback lookup; otherwise only the caller's enabled personal rows.
    let rows = if sp
        .registry
        .may_use_install_models(user)
        .await
        .map_err(|e| e.to_string())?
    {
        sp.registry.get_all_models().await
    } else if let Some(user) = user {
        sp.registry.get_personal_models(user).await
    } else {
        Ok(Vec::new())
    }
    .map_err(|e| e.to_string())?;
    let name = row.name.clone();
    std::iter::once(row)
        .chain(rows.into_iter().filter(|r| r.name != name))
        .find(|r| (if tools { serves_tools(r) } else { serves_text(r) }) && runs_locally(r))
        .ok_or_else(|| {
            let label = LEVEL_LABELS[usize::try_from(level.clamp(1, 4) - 1).unwrap_or(0)];
            format!(
                "This conversation holds {} content (protection level {level}), which stays on local models, and no local model is bound. Bind a local model (Models page) or start a new conversation for other work.",
                label.to_lowercase()
            )
        })
}

impl SummaryModels for Models {
    fn summary_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<SummaryModel, String>> {
        Box::pin(async move {
            let state = self.0.upgrade().ok_or("front shut down")?;
            let sp = Speech::new(&state).map_err(|e| e.to_string())?;
            let default = sp
                .registry
                .get_default_model()
                .await
                .map_err(|e| e.to_string())?
                .ok_or("No model configured for session compaction")?;
            let row = local_row_instead(&state, &sp, default, session_id, false, None).await?;
            // Through the keyed provider: a CLI row summarises too.
            let model = crate::agent_host::KeyedProvider::new(&state, row.clone())
                .in_session(session_id.to_owned());
            Ok(SummaryModel::of(row, model))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_and_embedding_model_ids_do_not_serve_text() {
        for id in ["llama3", "qwen2.5:7b", "ttsx-model"] {
            assert!(!media_model_id(id), "{id}");
        }
        for id in [
            "nomic-Embed-text",
            "glm-ocr",
            "piper",
            "gpt-4o-mini-tts",
            "tts",
            "kokoro",
        ] {
            assert!(media_model_id(id), "{id}");
        }
    }
}
