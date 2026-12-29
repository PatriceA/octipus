//! The model resolver for request paths, ported from
//! `src/models/resolve-model.ts` and the lane table of `src/models/topics.ts`.
//!
//! - [`resolve_by_topic`]: which row runs a topic for a requester — the
//!   model the conversation's workspace sets ([`crate::workspace`]), the
//!   payer's personal binding (text lanes only), the install binding, then the
//!   install default when the caller asks for it (root agent only).
//! - [`resolve_by_name`]: an explicit choice resolves only to a row the
//!   requester may see; another user's personal row resolves to nothing.
//!
//! A sponsored turn runs on the sponsor's models instead of the requester's
//! own. Someone the install's models are not for gets their own first enabled
//! row on a text lane, and no install row by name.
//!
//! Which CLI model ids have a shared-space mode (`getCLIToolConfig` +
//! `CLI_SPACE_MODES`) lives with the CLI adapters (octipus-tools), which
//! depend on this crate; callers pass it in as `cli_space_mode`.

use crate::registry::{ModelConfigRow, ModelRegistry, Sponsor};
use crate::workspace::{ResolveError, Slot, workspace_setting};

/// `TOPICS`: every canonical lane and its model class (`TopicKind`).
pub const TOPICS: [(&str, &str); 12] = [
    ("build", "text"),
    ("everyday", "text"),
    ("verify", "text"),
    ("research", "text"),
    ("background", "background"),
    ("vision", "vision"),
    ("ocr", "ocr"),
    ("image_generation", "image_generation"),
    ("transcription", "transcription"),
    ("speech", "speech"),
    ("embedding", "embedding"),
    ("decision", "decision"),
];

/// `canonicalTopic`: a retired topic value (`RETIRED_TOPIC_ALIASES`) to its
/// lane; any other value unchanged.
#[must_use]
pub fn canonical_topic(topic: &str) -> &str {
    match topic {
        "agents" | "coding" | "architecture" | "design" | "devops" | "security" | "data" | "ai"
        | "finance" | "automation" => "build",
        "writing" | "chat" | "voice" | "general" | "communication" | "pm" | "simple" | "local" => {
            "everyday"
        }
        "review" | "qa" => "verify",
        "memory_extraction" | "knowledge_review" | "evaluation" | "summarization"
        | "tool_translation" | "skill_distillation" => "background",
        t => t,
    }
}

/// `topicKind`: the model class of a topic; unknown topics are text lanes.
#[must_use]
pub fn topic_kind(topic: &str) -> &'static str {
    let canonical = canonical_topic(topic);
    TOPICS
        .iter()
        .find(|(value, _)| *value == canonical)
        .map_or("text", |(_, kind)| kind)
}

/// `isPersonalBindableTopic`: personal rows bind only known `text` lanes.
#[must_use]
pub fn is_personal_bindable_topic(topic: &str) -> bool {
    let canonical = canonical_topic(topic);
    TOPICS
        .iter()
        .any(|(value, kind)| *value == canonical && *kind == "text")
}

/// A member's role in a shared space (`SpaceRole`), as far as the resolver
/// needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceRole {
    Owner,
    Editor,
    Commenter,
    Viewer,
    Guest,
}

impl SpaceRole {
    /// The stored role name; `None` for an unknown one (Node throws).
    #[must_use]
    pub fn parse(role: &str) -> Option<Self> {
        Some(match role {
            "owner" => Self::Owner,
            "editor" => Self::Editor,
            "commenter" => Self::Commenter,
            "viewer" => Self::Viewer,
            "guest" => Self::Guest,
            _ => return None,
        })
    }

    /// `can(role, 'run_agent_write')`.
    #[must_use]
    pub const fn may_run_agent_write(self) -> bool {
        matches!(self, Self::Owner | Self::Editor)
    }
}

/// Who a resolution serves.
#[derive(Debug, Clone, Copy, Default)]
pub struct Requester<'a> {
    /// Absent (system work) ⇒ install rows only. Required by name.
    pub user_id: Option<&'a str>,
    /// The session runs in a shared space: install CLI rows need
    /// `cliAgent.sharedUse` (D14).
    pub in_space: bool,
    /// A commenter's turns use API models only (§5.6).
    pub space_role: Option<SpaceRole>,
    /// A sponsored turn: the sponsor's models replace the requester's own.
    pub sponsor: Option<&'a Sponsor>,
    /// The conversation's workspace, whose model settings come first. `None`
    /// for work of no workspace.
    pub workspace: Option<&'a str>,
    /// The role that runs: the workspace may set a model for it.
    pub role: Option<&'a str>,
}

/// `personalRowAllowed`: an install row always; a personal row for its owner,
/// or in a sponsored turn when it is one of the sponsor's models. A personal
/// CLI row is a sponsor model only for the sponsor themself: a CLI child gets
/// the row's credential in its environment, readable by whoever drives it.
#[must_use]
pub fn personal_row_allowed(
    row: &ModelConfigRow,
    user: Option<&str>,
    sponsor: Option<&Sponsor>,
) -> bool {
    let Some(owner) = row.owner_user_id.as_deref() else {
        return true;
    };
    if let Some(s) = sponsor {
        if row.provider == "cli" && Some(s.user_id.as_str()) != user {
            return false;
        }
        return owner == s.user_id && s.models.contains(&row.name);
    }
    Some(owner) == user
}

/// `usableInSpace`: API rows always; a CLI row not for a role without
/// `run_agent_write`, not when its adapter has no space mode, and as an
/// install row only when the operator marked it `cliAgent.sharedUse`.
#[must_use]
pub fn usable_in_space(
    row: &ModelConfigRow,
    space_role: Option<SpaceRole>,
    cli_space_mode: &(dyn Fn(&str) -> bool + Sync),
) -> bool {
    if row.provider != "cli" {
        return true;
    }
    if space_role.is_some_and(|r| !r.may_run_agent_write()) || !cli_space_mode(&row.model_id) {
        return false;
    }
    row.owner_user_id.is_some() || row.metadata["cliAgent"]["sharedUse"] == true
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
#[must_use]
pub fn serves_text(row: &ModelConfigRow) -> bool {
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
        || topics
            .iter()
            .any(|t| matches!(topic_kind(t), "text" | "background"))
}

fn is_real_user(user: &str) -> bool {
    !user.is_empty() && user != "system"
}

/// `isRegisteredModel`: whether `name_or_id` names an install row (any org,
/// any state) or one of `user`'s own. The reserved personal namespace `u/` is
/// refused without a lookup, so it reveals nothing about other users' rows.
///
/// # Errors
/// Database failure.
pub async fn is_registered_model(
    registry: &ModelRegistry,
    name_or_id: &str,
    user: &str,
) -> Result<bool, sqlx::Error> {
    if name_or_id.starts_with("u/") {
        return Ok(true);
    }
    registry.is_registered(name_or_id, user).await
}

/// `resolveModel({ userId, topic, backup, fallbackToDefault, … })`, after the
/// workspace's own setting.
///
/// `backup` picks the lane's backup binding (personal bindings have none);
/// `fallback_to_default` falls back to the install default when the lane is
/// unbound (root agent only; worker lanes fail loud).
///
/// # Errors
/// Database failure, or a workspace setting whose model cannot be used.
pub async fn resolve_by_topic(
    registry: &ModelRegistry,
    cli_space_mode: &(dyn Fn(&str) -> bool + Sync),
    who: Requester<'_>,
    topic: &str,
    backup: bool,
    fallback_to_default: bool,
) -> Result<Option<ModelConfigRow>, ResolveError> {
    let user = who.user_id;
    let slot = if backup { Slot::Backup } else { Slot::Primary };
    if let Some(set) =
        workspace_setting(registry, who.workspace, user, topic, who.role, slot).await?
    {
        return set.model(registry).await.map(Some);
    }
    let usable =
        |r: &ModelConfigRow| !who.in_space || usable_in_space(r, who.space_role, cli_space_mode);
    let allowed = |r: &ModelConfigRow| personal_row_allowed(r, user, who.sponsor);
    let canonical = canonical_topic(topic);
    // The payer: the sponsor in a sponsored turn, the requester otherwise.
    let payer = who.sponsor.map_or(user, |s| Some(s.user_id.as_str()));
    if let Some(payer) = payer.filter(|p| is_real_user(p) && is_personal_bindable_topic(topic)) {
        if !backup
            && let Some(personal) = registry.get_user_binding(payer, canonical).await?
            && usable(&personal)
            && allowed(&personal)
        {
            return Ok(Some(personal));
        }
        // Text lanes for someone the install's models are not for: their own
        // first enabled row instead (install work keeps its lanes).
        if !registry.may_use_install_models(Some(payer)).await? {
            if backup {
                return Ok(None);
            }
            return Ok(registry
                .get_personal_models(payer)
                .await?
                .into_iter()
                .find(|r| r.is_enabled && usable(r) && allowed(r)));
        }
    }
    let install = if backup {
        registry.get_backup_model_for_topic(canonical).await?
    } else {
        registry.get_model_for_topic(canonical).await?
    };
    if let Some(row) = install.filter(|r| usable(r)) {
        return Ok(Some(row));
    }
    if !fallback_to_default {
        return Ok(None);
    }
    Ok(registry.get_default_model().await?.filter(|r| usable(r)))
}

/// The plugin row `name` that a binding named (a lane's executor, or the
/// model a route already chose), for a turn `payer` pays for (`None`: the
/// install's own work). `None`: not bound any more, off, or the payer may
/// not use the install's models. [`resolve_by_name`] never returns a plugin
/// row.
///
/// # Errors
/// Database failure.
pub async fn resolve_bound_plugin(
    registry: &ModelRegistry,
    payer: Option<&str>,
    name: &str,
) -> Result<Option<ModelConfigRow>, sqlx::Error> {
    if let Some(payer) = payer
        && !registry.may_use_install_models(Some(payer)).await?
    {
        return Ok(None);
    }
    registry.get_bound_plugin_model(name).await
}

/// `resolveModel({ userId, name, … })`: a row name or a provider model id,
/// resolved only to a row `user` may use (`who.user_id` is ignored).
///
/// # Errors
/// Database failure (also a `user` that is not a uuid where Node's query
/// fails on it).
pub async fn resolve_by_name(
    registry: &ModelRegistry,
    cli_space_mode: &(dyn Fn(&str) -> bool + Sync),
    who: Requester<'_>,
    user: &str,
    name: &str,
) -> Result<Option<ModelConfigRow>, sqlx::Error> {
    let sponsor = who.sponsor;
    let sponsor_row = match sponsor {
        Some(s) if s.models.iter().any(|m| m == name) => registry
            .get_model(name)
            .await?
            .filter(|r| personal_row_allowed(r, Some(user), sponsor)),
        _ => None,
    };
    // An install row is visible by the payer's access (the sponsor's in a
    // sponsored turn); a personal row only to its owner.
    let viewer = match sponsor {
        Some(s) if !registry.may_use_install_models(Some(user)).await? => s.user_id.as_str(),
        _ => user,
    };
    let install_only = |r: Option<ModelConfigRow>| r.filter(|r| r.owner_user_id.is_none());
    let mut row = sponsor_row;
    if row.is_none() {
        row = registry.get_model_visible_to(name, user).await?;
    }
    if row.is_none() && viewer != user {
        row = install_only(registry.get_model_visible_to(name, viewer).await?);
    }
    if row.is_none() {
        row = registry
            .get_model_by_model_id_visible_to(name, user)
            .await?;
    }
    if row.is_none() && viewer != user {
        row = install_only(
            registry
                .get_model_by_model_id_visible_to(name, viewer)
                .await?,
        );
    }
    let Some(row) = row.filter(|r| r.is_enabled) else {
        return Ok(None);
    };
    if !personal_row_allowed(&row, Some(user), sponsor)
        || (who.in_space && !usable_in_space(&row, who.space_role, cli_space_mode))
    {
        return Ok(None);
    }
    let payer = sponsor.map_or(user, |s| s.user_id.as_str());
    if row.owner_user_id.is_none() && !registry.may_use_install_models(Some(payer)).await? {
        return Ok(None);
    }
    Ok(Some(row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_canonicalise_and_classify() {
        assert_eq!(canonical_topic("coding"), "build");
        assert_eq!(canonical_topic("qa"), "verify");
        assert_eq!(canonical_topic("summarization"), "background");
        assert_eq!(canonical_topic("nope"), "nope");
        assert_eq!(topic_kind("chat"), "text");
        assert_eq!(topic_kind("memory_extraction"), "background");
        assert_eq!(topic_kind("embedding"), "embedding");
        assert_eq!(topic_kind("nope"), "text");
        assert!(is_personal_bindable_topic("review"));
        assert!(!is_personal_bindable_topic("background"));
        assert!(!is_personal_bindable_topic("nope"));
    }

    #[test]
    fn space_roles() {
        assert_eq!(SpaceRole::parse("editor"), Some(SpaceRole::Editor));
        assert_eq!(SpaceRole::parse("admin"), None);
        assert!(SpaceRole::Owner.may_run_agent_write());
        assert!(!SpaceRole::Commenter.may_run_agent_write());
        assert!(!SpaceRole::Guest.may_run_agent_write());
    }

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
