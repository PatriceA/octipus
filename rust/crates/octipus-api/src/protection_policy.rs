//! Where protected content may be processed (docs/PROTECTION-LEVELS.md):
//! which model may answer at a level, which local model steps in for one
//! that may not, and what this install lacks to protect anything.
//!
//! - Level 4 stays on local models.
//! - Level 3 stays on local models too, or, where the owner allows it
//!   (`protection.remoteAtLevel3`), goes to an API model after a local model
//!   replaced what identifies someone ([`crate::anonymize`]).
//! - A vendor CLI reads files and calls tools itself, so nothing can be
//!   replaced on its way out: from level 3 a local model answers instead.

use octipus_models::content::{Content, UNCLEAR};
use octipus_models::registry::{ModelConfigRow, ModelRegistry, PLUGIN_PROVIDER};
use serde_json::{Value, json};

use crate::AppState;
use crate::gateway::handlers::compaction::{serves_text, serves_tools};
use crate::routes::voice::engines::LEVEL_LABELS;
use crate::routes::voice::speech::runs_locally;

pub(crate) const MODULE: &str = "protection";
const LOCAL_MODEL: &str = "protection.localModel";
const REMOTE_AT_LEVEL_3: &str = "protection.remoteAtLevel3";

/// From this level on, content only leaves through a local model.
pub(crate) const CONFIDENTIAL: i64 = 3;

/// Where a local model is set up.
pub(crate) const SET_UP: &str = "Set one up on the Models page: an Ollama model on this network, or a custom endpoint with \u{201c}Runs on this machine / network\u{201d} switched on. It needs tool calling. If there are several, Settings \u{2192} Modules \u{2192} Protection levels says which one is used.";

/// The level of `content`: the highest of its own and its sources'. A
/// conversation counts with its stored level, the one it had when it was
/// deleted, or one this process raised and has not written through yet. One
/// that cannot be read, one that stored text was written in and of which
/// nothing is known, and a document nobody classified are unclear.
pub(crate) async fn level_of(db: &sqlx::PgPool, content: &Content) -> i64 {
    let mut level = content.level();
    if !content.sessions().is_empty() || !content.origins().is_empty() {
        level = level.max(of_conversations(db, content).await);
    }
    if !content.documents().is_empty() {
        let found: Result<Vec<Option<i16>>, _> =
            sqlx::query_scalar("SELECT protection_level FROM documents WHERE id::text = ANY($1)")
                .bind(content.documents())
                .fetch_all(db)
                .await;
        level = level.max(match found {
            Ok(rows) if rows.len() == content.documents().len() => rows
                .into_iter()
                .map(|l| Content::of_level(l.map(i64::from)).level())
                .max()
                .unwrap_or(UNCLEAR),
            Ok(_) => UNCLEAR,
            Err(err) => {
                tracing::warn!(%err, "The level of a document could not be read; it counts as 4");
                UNCLEAR
            }
        });
    }
    level
}

/// The id as Postgres writes it; `None`: it is no uuid.
fn uuid_text(id: &str) -> Option<String> {
    uuid::Uuid::parse_str(id).ok().map(|id| id.to_string())
}

/// The highest level of the conversations of `content`.
async fn of_conversations(db: &sqlx::PgPool, content: &Content) -> i64 {
    let ids: Vec<String> = content
        .sessions()
        .iter()
        .chain(content.origins())
        .filter_map(|id| uuid_text(id))
        .collect();
    let known: Vec<(String, i16)> = match sqlx::query_as(
        "SELECT id::text, greatest(protection_level, 1)::int2 FROM sessions WHERE id = ANY($1::uuid[])
         UNION ALL SELECT session_id::text, protection_level FROM deleted_session_levels WHERE session_id = ANY($1::uuid[])",
    )
    .bind(&ids)
    .fetch_all(db)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(%err, "The level of a conversation could not be read; it counts as 4");
            return UNCLEAR;
        }
    };
    let one = |id: &String, unknown: i64| {
        let raised = octipus_tools::session_level::raised_level(id).unwrap_or(1);
        let Some(uuid) = uuid_text(id) else {
            return UNCLEAR;
        };
        let stored = known.iter().filter(|(k, _)| *k == uuid).map(|(_, l)| *l);
        raised.max(stored.max().map_or(unknown, i64::from))
    };
    // A conversation that is not stored yet holds nothing.
    let sessions = content.sessions().iter().map(|id| one(id, 1));
    let origins = content.origins().iter().map(|id| one(id, UNCLEAR));
    sessions.chain(origins).max().unwrap_or(1)
}

/// What a text carries, as stored beside it in `written_in` and
/// `written_level`: its conversations, and the highest level of the rest
/// (`None`: there is no rest). [`written`] reads it.
pub(crate) fn origins_of(content: &Content) -> (Vec<String>, Option<i16>) {
    let all = content.sessions().iter().chain(content.origins());
    let mut ids = Vec::new();
    // A conversation without a real id, and a document, whose level is read
    // before it gets here, have nothing to be found by later.
    let mut level = if content.documents().is_empty() {
        content.level()
    } else {
        UNCLEAR
    };
    for id in all {
        match uuid_text(id) {
            Some(id) => ids.push(id),
            None => level = UNCLEAR,
        }
    }
    (ids, i16::try_from(level).ok().filter(|l| *l > 1))
}

/// The content [`origins_of`] stored; `None`: nothing was.
pub(crate) fn written(ids: Vec<String>, level: Option<i16>) -> Option<Content> {
    if ids.is_empty() && level.is_none() {
        return None;
    }
    let level = level.map_or_else(Content::unprotected, |l| {
        Content::of_level(Some(i64::from(l)))
    });
    Some(level.and(Content::written_in(ids)))
}

/// The highest level another text may have to go into a call over `content` on
/// `row` without raising what the call carries; `None`: any, because the row
/// is local or protection is off.
pub(crate) async fn ceiling(
    state: &AppState,
    db: &sqlx::PgPool,
    row: &ModelConfigRow,
    content: &Content,
) -> Option<i64> {
    if runs_locally(row) {
        return None;
    }
    let native = state.native.as_ref()?;
    if !crate::routes::tool_registry::enabled_modules(native)
        .await
        .contains(MODULE)
    {
        return None;
    }
    Some(level_of(db, content).await)
}

/// The settings that decide it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Policy {
    /// Level 3 may go to an API model once anonymized.
    pub(crate) remote_at_3: bool,
    /// `protection.localModel`: the local model to use, by name.
    pub(crate) preferred: Option<String>,
}

impl Policy {
    /// From the settings `get` reads.
    pub(crate) fn read(get: impl Fn(&str) -> Option<Value>) -> Self {
        Self {
            remote_at_3: get(REMOTE_AT_LEVEL_3) == Some(Value::Bool(true)),
            preferred: get(LOCAL_MODEL)
                .and_then(|v| v.as_str().map(|s| s.trim().to_owned()))
                .filter(|s| !s.is_empty()),
        }
    }

    /// The policy in force, read from the stored settings.
    ///
    /// # Errors
    /// The settings cannot be read.
    pub(crate) async fn load(state: &AppState) -> Result<Self, String> {
        let settings = crate::routes::settings::ctx(state)
            .await
            .map_err(|e| e.to_string())?;
        let remote = settings.get(REMOTE_AT_LEVEL_3).await;
        let local = settings.get(LOCAL_MODEL).await;
        let (remote, local) = (
            remote.map_err(|e| e.to_string())?,
            local.map_err(|e| e.to_string())?,
        );
        Ok(Self::read(|key| {
            Some(if key == LOCAL_MODEL {
                local.clone()
            } else {
                remote.clone()
            })
        }))
    }

    /// The level from which `row` may not answer.
    pub(crate) fn local_from(&self, row: &ModelConfigRow) -> i64 {
        if row.provider == PLUGIN_PROVIDER {
            // Always remote, never level 3 (which `remoteAt3` opens to other
            // remote models), and no higher than the package may receive.
            let cap = row
                .metadata
                .pointer("/plugin/maxProtection")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            return cap.saturating_add(1).min(CONFIDENTIAL);
        }
        if runs_locally(row) {
            i64::MAX
        } else if self.remote_at_3 && row.provider != "cli" {
            CONFIDENTIAL + 1
        } else {
            CONFIDENTIAL
        }
    }

    /// The local model of `rows` that is used: the one the setting names,
    /// else the default model, else the first by priority and name. `tools`:
    /// it runs an agent.
    pub(crate) fn choose<'a>(
        &self,
        rows: &'a [ModelConfigRow],
        tools: bool,
    ) -> Option<&'a ModelConfigRow> {
        let able = || {
            rows.iter().filter(|r| {
                runs_locally(r)
                    && if tools {
                        serves_tools(r)
                    } else {
                        serves_text(r)
                    }
            })
        };
        able()
            .find(|r| self.preferred.as_deref() == Some(&r.name))
            .or_else(|| able().find(|r| r.is_default))
            .or_else(|| able().next())
    }

    /// `rows` with the one the setting names first, then the default.
    pub(crate) fn sort(&self, rows: &mut [ModelConfigRow]) {
        rows.sort_by_key(|r| (self.preferred.as_deref() != Some(&r.name), !r.is_default));
    }
}

/// The local models `user` may use (`None`: the install itself): the
/// install's, where they are for them, and their own.
///
/// # Errors
/// The database cannot be read.
pub(crate) async fn local_rows(
    registry: &ModelRegistry,
    user: Option<&str>,
) -> Result<Vec<ModelConfigRow>, String> {
    let e = |e: sqlx::Error| e.to_string();
    let mut rows = match user {
        Some(user)
            if !registry
                .may_use_install_models(Some(user))
                .await
                .map_err(e)? =>
        {
            Vec::new()
        }
        _ => registry.get_all_models().await.map_err(e)?,
    };
    if let Some(user) = user.filter(|u| crate::pipeline::workspace::is_uuid(u)) {
        rows.extend(registry.get_personal_models(user).await.map_err(e)?);
    }
    rows.retain(|r| r.is_enabled && runs_locally(r));
    Ok(rows)
}

/// Why none of the local models in `rows` can run a protected conversation;
/// `None` when one can.
pub(crate) fn missing(policy: &Policy, rows: &[ModelConfigRow]) -> Option<String> {
    if policy.choose(rows, true).is_some() {
        return None;
    }
    let text: Vec<&str> = rows
        .iter()
        .filter(|r| serves_text(r))
        .map(|r| r.name.as_str())
        .collect();
    Some(if text.is_empty() {
        "no local model is set up".into()
    } else {
        format!(
            "no local model can call tools, which a chat needs (found: {})",
            text.join(", ")
        )
    })
}

pub(crate) fn label(level: i64) -> String {
    LEVEL_LABELS[usize::try_from(level.clamp(1, 4) - 1).unwrap_or(0)].to_lowercase()
}

/// `ProtectionRoutingError`'s message, and what to do about it.
pub(crate) fn refusal(level: i64, what: &str) -> String {
    format!(
        "This conversation holds {} content (protection level {level}), which stays on local models, and {what}. {SET_UP} For other work, start a new conversation.",
        label(level)
    )
}

/// [`refusal`] for `content`: only a call of a conversation names one.
pub(crate) fn refusal_for(content: &Content, level: i64, what: &str) -> String {
    if content.session().is_some() {
        return refusal(level, what);
    }
    format!(
        "This is {} content (protection level {level}), which stays on local models, and {what}. {SET_UP}",
        label(level)
    )
}

/// What the web says about protection (`GET /api/modules`): the local
/// models to choose from, the one used, and why there is none.
///
/// # Errors
/// The settings or the models cannot be read.
pub(crate) async fn status(
    state: &AppState,
    registry: &ModelRegistry,
    user: Option<&str>,
) -> Result<Value, String> {
    let policy = Policy::load(state).await?;
    let rows = local_rows(registry, user).await?;
    let able: Vec<&str> = rows
        .iter()
        .filter(|r| serves_tools(r))
        .map(|r| r.name.as_str())
        .collect();
    Ok(json!({
        "localModel": policy.choose(&rows, true).map(|r| &r.name),
        "localModels": able,
        "preferred": policy.preferred,
        "externalConfidential": policy.remote_at_3,
        "missing": missing(&policy, &rows).map(|why| format!("Protection needs a local model, and {why}. {SET_UP}")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, provider: &str, local: bool) -> ModelConfigRow {
        ModelConfigRow {
            name: name.into(),
            supports_tools: true,
            metadata: if local {
                json!({ "dataPolicy": { "hosting": "local" } })
            } else {
                Value::Null
            },
            ..crate::agent_host::raw_row(provider, name)
        }
    }

    #[test]
    fn confidential_content_goes_out_only_where_it_can_be_anonymized() {
        let (local, api, cli) = (
            row("l", "ollama", true),
            row("a", "openai", false),
            row("c", "cli", false),
        );
        let strict = Policy::default();
        assert_eq!(strict.local_from(&api), 3);
        assert_eq!(strict.local_from(&cli), 3);
        let open = Policy {
            remote_at_3: true,
            ..Policy::default()
        };
        assert_eq!(open.local_from(&api), 4);
        // A vendor CLI reads the files itself.
        assert_eq!(open.local_from(&cli), 3);
        assert_eq!(open.local_from(&local), i64::MAX);
    }

    #[test]
    fn the_local_model_is_the_chosen_one_then_the_default_then_the_first() {
        let mut rows = vec![
            row("remote", "openai", false),
            row("first", "ollama", true),
            row("main", "ollama", true),
            row("picked", "ollama", true),
        ];
        let name =
            |p: &Policy, rows: &[ModelConfigRow]| p.choose(rows, true).map(|r| r.name.clone());
        let auto = Policy::default();
        assert_eq!(name(&auto, &rows).as_deref(), Some("first"));
        rows[2].is_default = true;
        assert_eq!(name(&auto, &rows).as_deref(), Some("main"));
        let named = Policy {
            preferred: Some("picked".into()),
            ..Policy::default()
        };
        assert_eq!(name(&named, &rows).as_deref(), Some("picked"));
        // One that cannot run an agent is passed over, and never for a remote one.
        rows[3].supports_tools = false;
        assert_eq!(name(&named, &rows).as_deref(), Some("main"));
        assert_eq!(missing(&auto, &rows), None);
        assert!(
            missing(&auto, &rows[..1])
                .unwrap()
                .contains("no local model")
        );
        assert!(missing(&auto, &rows[3..]).unwrap().contains("picked"));
    }
}

#[cfg(test)]
mod origin_tests;
#[cfg(test)]
pub(crate) mod pg_tests;
