//! The models a personal workspace sets for its own work
//! (`workspace_models`): per text lane a primary, a backup and an executor, for
//! the background lane a primary, and one model per role.
//!
//! This is the only place that reads them for work. Both resolvers
//! ([`crate::resolve`] and the swarm's lane routing) ask it first, by the
//! workspace of the conversation; without a setting they go on as before. Every
//! call reads the database, so a saved change applies to the next turn of every
//! process.
//!
//! A role's model comes before its lane's primary. It never replaces the
//! backup or the executor, which stay the lane's.
//!
//! A setting whose model cannot be used is an error that names the model, never
//! another model.

use crate::registry::{ModelConfigRow, ModelRegistry, is_uuid};
use crate::resolve::{canonical_topic, serves_text, topic_kind};

/// Which model of a lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Primary,
    Backup,
    /// Runs the planned steps of the lane.
    Executor,
}

impl Slot {
    /// The stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Backup => "backup",
            Self::Executor => "executor",
        }
    }
}

/// Why a topic has no model to run on.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// The workspace sets a model that cannot be used, as the user reads it.
    #[error("{0}")]
    Workspace(String),
}

/// One setting of a workspace that applies to a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub model_name: String,
    /// The role it is for; `None`: it is for a topic.
    pub role: Option<String>,
    /// `the role 'coding'` or `the backup of the topic 'build'`, for messages.
    what: String,
    user: String,
}

impl Setting {
    /// From `(scope, name, slot, model_name)`.
    fn of((scope, name, slot, model_name): (String, String, String, String), user: &str) -> Self {
        let role = (scope == "role").then(|| name.clone());
        Self {
            model_name,
            what: match (&role, slot.as_str()) {
                (Some(_), _) => format!("the role '{name}'"),
                (None, "primary") => format!("the topic '{name}'"),
                (None, slot) => format!("the {slot} of the topic '{name}'"),
            },
            role,
            user: user.to_owned(),
        }
    }

    /// The model's row.
    ///
    /// # Errors
    /// Database failure, or the model cannot be used by the owner any more.
    pub async fn model(&self, registry: &ModelRegistry) -> Result<ModelConfigRow, ResolveError> {
        match usable_model(registry, &self.user, &self.model_name).await? {
            Ok(row) => Ok(ModelConfigRow {
                from_workspace: true,
                ..row
            }),
            Err(why) => Err(ResolveError::Workspace(format!(
                "This workspace uses the model '{}' for {}, but it {why}. Choose another one in the workspace's setup.",
                self.model_name, self.what
            ))),
        }
    }
}

/// The row of a model a workspace may name: one its owner sees, that is on
/// and can chat. The inner error says what is wrong, to follow "it".
///
/// # Errors
/// Database failure.
pub async fn usable_model(
    registry: &ModelRegistry,
    user: &str,
    name: &str,
) -> Result<Result<ModelConfigRow, &'static str>, sqlx::Error> {
    // One answer for a removed model and one the user may not see.
    let Some(row) = registry.get_model_visible_to(name, user).await? else {
        return Ok(Err("was removed or is not available to you"));
    };
    if !row.is_enabled {
        return Ok(Err("is turned off"));
    }
    if !serves_text(&row) {
        return Ok(Err("cannot chat"));
    }
    Ok(Ok(row))
}

/// What `workspace` sets for this work of `user`: for a primary the role's
/// model first, then the lane's. `None`: the general setting applies. Shared
/// spaces, other users' workspaces and media lanes have none.
///
/// # Errors
/// Database failure.
pub async fn workspace_setting(
    registry: &ModelRegistry,
    workspace: Option<&str>,
    user: Option<&str>,
    topic: &str,
    role: Option<&str>,
    slot: Slot,
) -> Result<Option<Setting>, sqlx::Error> {
    let (Some(workspace), Some(user)) = (
        workspace.filter(|w| is_uuid(w)),
        user.filter(|u| is_uuid(u)),
    ) else {
        return Ok(None);
    };
    if !matches!(topic_kind(topic), "text" | "background") {
        return Ok(None);
    }
    let found: Option<(String, String, String, String)> = sqlx::query_as(
        "SELECT m.scope, m.name, m.slot, m.model_name
           FROM workspace_models m JOIN workspaces w ON w.id = m.workspace_id
          WHERE m.workspace_id = $1::uuid AND w.kind = 'personal' AND w.user_id = $2::uuid
            AND m.slot = $5
            AND ((m.scope = 'role' AND m.name = $4) OR (m.scope = 'topic' AND m.name = $3))
          ORDER BY m.scope = 'role' DESC LIMIT 1",
    )
    .bind(workspace)
    .bind(user)
    .bind(canonical_topic(topic))
    .bind(role)
    .bind(slot.as_str())
    .fetch_optional(registry.db())
    .await?;
    Ok(found.map(|row| Setting::of(row, user)))
}

/// Everything `workspace` sets for the work of `user`, topics after roles.
/// None for a shared space and another user's workspace.
///
/// # Errors
/// Database failure.
pub async fn workspace_settings(
    registry: &ModelRegistry,
    workspace: Option<&str>,
    user: Option<&str>,
) -> Result<Vec<Setting>, sqlx::Error> {
    let (Some(workspace), Some(user)) = (
        workspace.filter(|w| is_uuid(w)),
        user.filter(|u| is_uuid(u)),
    ) else {
        return Ok(Vec::new());
    };
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT m.scope, m.name, m.slot, m.model_name
           FROM workspace_models m JOIN workspaces w ON w.id = m.workspace_id
          WHERE m.workspace_id = $1::uuid AND w.kind = 'personal' AND w.user_id = $2::uuid
          ORDER BY m.scope, m.name, m.slot",
    )
    .bind(workspace)
    .bind(user)
    .fetch_all(registry.db())
    .await?;
    Ok(rows.into_iter().map(|row| Setting::of(row, user)).collect())
}
