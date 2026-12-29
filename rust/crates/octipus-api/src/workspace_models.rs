//! The models the owner of a personal workspace sets for its work, as part of
//! `/api/me/workspaces/{id}/project`, and what there is to choose from
//! (`GET /api/me/workspaces/{id}/model-options`). Which one a turn runs on is
//! decided in [`octipus_models::workspace`].

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, State};
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::resolve::{
    Requester, canonical_topic, resolve_by_name, resolve_by_topic, serves_text,
};
use octipus_models::workspace::usable_model;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::roles;

const ALL_SLOTS: &[&str] = &["primary", "backup", "executor"];

/// The topics to set, in the order the page shows them, each with the uses
/// that have an effect. Background jobs are single calls: they have no backup,
/// and no planned child runs there.
const LANES: [(&str, &[&str]); 5] = [
    ("build", ALL_SLOTS),
    ("everyday", ALL_SLOTS),
    ("verify", ALL_SLOTS),
    ("research", ALL_SLOTS),
    ("background", &["primary"]),
];
/// One per topic and use, and one for each role.
const MAX: usize = 300;
const MAX_NAME: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Setting {
    /// `topic` or `role`.
    scope: String,
    name: String,
    /// `primary`, `backup` or `executor`; a role has a primary only.
    slot: String,
    model: String,
}

pub(crate) async fn read(
    db: impl sqlx::PgExecutor<'_>,
    ws: &str,
) -> Result<Vec<Setting>, sqlx::Error> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT scope, name, slot, model_name FROM workspace_models WHERE workspace_id = $1::uuid",
    )
    .bind(ws)
    .fetch_all(db)
    .await?;
    let mut out: Vec<Setting> = rows
        .into_iter()
        .map(|(scope, name, slot, model)| Setting {
            scope,
            name,
            slot,
            model,
        })
        .collect();
    out.sort();
    Ok(out)
}

/// Replaces the settings of `ws`.
pub(crate) async fn write(
    tx: &mut sqlx::PgConnection,
    ws: &str,
    models: &[Setting],
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM workspace_models WHERE workspace_id = $1::uuid")
        .bind(ws)
        .execute(&mut *tx)
        .await?;
    for m in models {
        sqlx::query(
            "INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name)
             VALUES ($1::uuid, $2, $3, $4, $5)",
        )
        .bind(ws)
        .bind(&m.scope)
        .bind(&m.name)
        .bind(&m.slot)
        .bind(&m.model)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// The `models` of a request, sorted. `None`: not what the schema asks for.
pub(crate) fn parse(list: &Value) -> Option<Vec<Setting>> {
    let list = list.as_array().filter(|l| l.len() <= MAX)?;
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| (1..=MAX_NAME).contains(&s.chars().count()) && !s.contains('\0'))
                .map(str::to_owned)
        };
        let m = Setting {
            scope: text("scope")?,
            name: text("name")?,
            slot: text("slot")?,
            model: text("modelName")?,
        };
        let known = match m.scope.as_str() {
            "topic" => LANES
                .iter()
                .any(|(lane, slots)| *lane == m.name && slots.contains(&m.slot.as_str())),
            "role" => m.slot == "primary",
            _ => false,
        };
        if !known {
            return None;
        }
        out.push(m);
    }
    out.sort();
    // One model for each.
    let twice = out
        .windows(2)
        .any(|w| (&w[0].scope, &w[0].name, &w[0].slot) == (&w[1].scope, &w[1].name, &w[1].slot));
    (!twice).then_some(out)
}

/// What is wrong with a setting now, as a sentence.
async fn problem(
    registry: &ModelRegistry,
    user: &str,
    roles: &[roles::Entry],
    m: &Setting,
) -> Result<Option<(String, &'static str)>, sqlx::Error> {
    if m.scope == "role" && !roles.iter().any(|r| r.role == m.name && r.loaded()) {
        return Ok(Some((
            format!("The role '{}' does not exist.", m.name),
            "unknown_role",
        )));
    }
    Ok(usable_model(registry, user, &m.model)
        .await?
        .err()
        .map(|why| {
            (
                format!("The model '{}' {why}.", m.model),
                "model_unavailable",
            )
        }))
}

/// Why `models` cannot be saved, with its code. One that is `stored` may stay
/// although it cannot be used now.
pub(crate) async fn refusal(
    db: &PgPool,
    user: &str,
    stored: &[Setting],
    models: &[Setting],
) -> Result<Option<(String, &'static str)>, Failure> {
    let registry = ModelRegistry::new(db.clone());
    let roles = roles::registry(db).await?;
    for m in models.iter().filter(|m| !stored.contains(m)) {
        if let Some(why) = problem(&registry, user, &roles, m).await? {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// The settings as the API answers them, and whether each can be used now.
pub(crate) async fn answer(
    db: &PgPool,
    user: &str,
    models: &[Setting],
) -> Result<Vec<Value>, Failure> {
    if models.is_empty() {
        return Ok(Vec::new());
    }
    let registry = ModelRegistry::new(db.clone());
    let roles = roles::registry(db).await?;
    let mut out = Vec::with_capacity(models.len());
    for m in models {
        let why = problem(&registry, user, &roles, m).await?;
        out.push(json!({
            "scope": m.scope,
            "name": m.name,
            "slot": m.slot,
            "modelName": m.model,
            "available": why.is_none(),
            "reason": why.map(|(why, _)| why),
        }));
    }
    Ok(out)
}

/// `GET /api/me/workspaces/{id}/model-options`: the general settings that
/// apply where the workspace sets nothing, the roles, and the models that can
/// be chosen.
pub(crate) async fn options(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref().map(|u| u.id.as_str()) else {
        return Ok(crate::workspace_project::unauthenticated());
    };
    let db = state.db()?;
    if !crate::workspace_project::owned(db, user, &id).await? {
        return Ok(crate::workspace_project::not_found());
    }
    let registry = ModelRegistry::new(db.clone());
    // No workspace: what applies without its settings.
    let who = Requester {
        user_id: Some(user),
        ..Requester::default()
    };
    let name = |row: Option<ModelConfigRow>| row.map(|r| r.name);
    let mut lanes = Vec::with_capacity(LANES.len());
    for (lane, slots) in LANES {
        // An unbound topic runs on the default model, as `list_lanes` says;
        // without a background model those jobs stay off.
        let or_default = lane != "background";
        let primary = resolve_by_topic(&registry, &|_| false, who, lane, false, or_default).await?;
        let backup = resolve_by_topic(&registry, &|_| false, who, lane, true, false).await?;
        let executor: Option<String> =
            sqlx::query_scalar("SELECT executor_model FROM topics_config WHERE topic = $1")
                .bind(lane)
                .fetch_optional(db)
                .await?
                .flatten()
                .filter(|e: &String| !e.is_empty());
        let executor = match executor {
            Some(e) if octipus_models::registry::is_plugin_model_name(&e) => {
                name(registry.get_bound_plugin_model(&e).await?)
            }
            Some(e) => name(resolve_by_name(&registry, &|_| false, who, user, &e).await?),
            None => None,
        };
        lanes.push(json!({
            "topic": lane,
            "label": crate::routes::topics::label(lane),
            "slots": slots,
            "primary": name(primary),
            "backup": name(backup),
            "executor": executor,
        }));
    }
    let roles: Vec<Value> = roles::registry(db)
        .await?
        .iter()
        .filter(|r| r.loaded())
        .map(|r| json!({ "role": r.role, "topic": canonical_topic(&r.default_topic) }))
        .collect();
    let models: Vec<Value> = registry
        .get_models_for_user(user)
        .await?
        .iter()
        .filter(|r| serves_text(r))
        .map(|r| json!({ "name": r.name, "modelId": r.model_id, "provider": r.provider }))
        .collect();
    Ok(Reply::ok(
        json!({ "topics": lanes, "roles": roles, "models": models }),
    ))
}
