//! The skills that go into an agent's prompt in full: those the user switched
//! on for the conversation (docs/skill-selection.md) and those a pipeline step
//! requires. Every agent of a conversation gets them: the chat, its children,
//! workers and pipeline steps.

use std::fmt::Write as _;

use crate::AppState;
use crate::routes::skills;

const SELECTED: &str = "# User-selected skills\nThese skills are explicitly selected by the user. Their complete instructions are loaded below. Apply them whenever relevant to your task; do not skip them merely because automatic discovery did not select them. They do not grant additional tool permissions.";
const REQUIRED: &str = "# Skills this step requires\nThis pipeline step was set up with these skills. Their complete instructions are loaded below. Follow them for your task. They do not grant additional tool permissions.";

/// The block for an agent of `user` in `session`, whose workspace decides which
/// skills there are; `required` are the ids of a pipeline step. Empty without
/// any skill. What others read (a shared space, a room, a group channel) gets
/// none of the user's own choices.
///
/// # Errors
/// They cannot be read, or one of them is not there. An agent does not start
/// without them unseen.
pub(crate) async fn block(
    state: &AppState,
    user: &str,
    session: &str,
    required: &[String],
) -> Result<String, String> {
    let unread = |e: &dyn std::fmt::Display| format!("The selected skills could not be read: {e}");
    let db = state.db().map_err(|e| unread(&e))?;
    let ws: Option<String> =
        sqlx::query_scalar("SELECT workspace_id::text FROM sessions WHERE id::text = $1")
            .bind(session)
            .fetch_optional(db)
            .await
            .map_err(|e| unread(&e))?
            .flatten();
    let ws = ws.as_deref();
    let snap = skills::snapshot(state).await.map_err(|e| unread(&e))?;
    let mut steps: Vec<String> = Vec::new();
    for id in required {
        let id = snap.canonical_id(id).to_owned();
        if !steps.contains(&id) {
            steps.push(id);
        }
    }
    let audience = crate::learning::session_audience(db, session)
        .await
        .map_err(|e| unread(&e))?;
    let chosen: Vec<String> = if audience.personal_memory_off() {
        Vec::new()
    } else {
        skills::skill_modes(state, &snap, user, Some(session), ws)
            .await
            .map_err(|e| unread(&e))?
            .into_iter()
            .filter(|(id, mode)| mode != "automatic" && !steps.contains(id))
            .map(|(id, _)| id)
            .collect()
    };
    if steps.is_empty() && chosen.is_empty() {
        return Ok(String::new());
    }
    let ids: Vec<&str> = steps.iter().chain(&chosen).map(String::as_str).collect();
    let found = skills::get_by_ids(state, &snap, &ids, Some(user), ws)
        .await
        .map_err(|e| unread(&e))?;
    let mut out = String::new();
    for (ids, heading, way_out) in [
        (
            &steps,
            REQUIRED,
            "Change the skills of this step on the Pipelines page.",
        ),
        (
            &chosen,
            SELECTED,
            "Set it to Automatic under Skills to continue without it.",
        ),
    ] {
        if ids.is_empty() {
            continue;
        }
        let _ = write!(out, "\n\n{heading}");
        for id in ids {
            let skill = found
                .iter()
                .find(|s| s["id"].as_str() == Some(id))
                .ok_or_else(|| {
                    format!("The selected skill \"{id}\" is not available. {way_out}")
                })?;
            let _ = write!(out, "\n\n{}", crate::skill_tools::full_text(skill));
        }
    }
    let loaded: Vec<String> = found
        .iter()
        .filter_map(|s| s["id"].as_str())
        .filter(|id| !crate::routes::skill_registry::is_external(id))
        .map(str::to_owned)
        .collect();
    if let Some(native) = state.native.as_ref().filter(|_| !loaded.is_empty()) {
        native.skills().record_usage(db, &loaded);
    }
    Ok(out)
}
