//! The skills that go into an agent's prompt in full: those the user switched
//! on for the conversation (docs/skill-selection.md) and those a pipeline step
//! requires. Every agent of a conversation gets them: the chat, its children,
//! workers and pipeline steps.

use std::fmt::Write as _;

use serde_json::json;
use sqlx::{PgConnection, PgPool};

use crate::AppState;
use crate::routes::skills;

const SELECTED: &str = "# User-selected skills\nThese skills are explicitly selected by the user. Their complete instructions are loaded below. Apply them whenever relevant to your task; do not skip them merely because automatic discovery did not select them. They do not grant additional tool permissions.";
const REQUIRED: &str = "# Skills this step requires\nThis pipeline step was set up with these skills. Their complete instructions are loaded below. Follow them for your task. They do not grant additional tool permissions.";

/// The block for an agent of `user` in `session`, whose workspace decides which
/// skills there are; `required` are the ids of a pipeline step. Empty without
/// any skill. What others read (a shared space, a room, a group channel) gets
/// none of the user's own choices.
///
/// One of the user's own choices that is not there is left out, and the user is
/// told so ([`say_missing`]): it must not keep them from their agents.
///
/// # Errors
/// They cannot be read, or one the step requires is not there. A step never
/// runs without it.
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
    let there = |id: &str| found.iter().any(|s| s["id"].as_str() == Some(id));
    if let Some(id) = steps.iter().find(|id| !there(id)) {
        return Err(format!(
            "The selected skill \"{id}\" is not available. Change the skills of this step on the Pipelines page."
        ));
    }
    let (here, missing): (Vec<&String>, Vec<&String>) = chosen.iter().partition(|id| there(id));
    let here: Vec<String> = here.iter().flat_map(|id| snap.source_ids(id)).collect();
    back(db, &here, Some(user)).await.map_err(|e| unread(&e))?;
    for id in missing {
        say_missing(state, db, user, session, id)
            .await
            .map_err(|e| unread(&e))?;
    }
    let mut out = String::new();
    for (ids, heading) in [(&steps, REQUIRED), (&chosen, SELECTED)] {
        let mut texts = ids
            .iter()
            .filter_map(|id| found.iter().find(|s| s["id"].as_str() == Some(id)))
            .peekable();
        if texts.peek().is_some() {
            let _ = write!(out, "\n\n{heading}");
        }
        for skill in texts {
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

/// The skills `ids` are there, for `user` or for everybody: when one is missing
/// again, that is said again.
///
/// # Errors
/// The write fails.
pub(crate) async fn back(
    db: &PgPool,
    ids: &[String],
    user: Option<&str>,
) -> Result<(), sqlx::Error> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE skill_selections SET missing_since = NULL
          WHERE missing_since IS NOT NULL AND skill_id = ANY($1)
            AND ($2::text IS NULL OR user_id = $2)",
    )
    .bind(ids)
    .bind(user)
    .execute(db)
    .await?;
    Ok(())
}

/// The chosen skill `id` is missing: one notification for the user, for all
/// their chats, routines and channels, and one line in each chat that goes on
/// without it. Both come once until the skill has been [`back`], whichever
/// agent notices first: the choices of the skill hold since when it is missing,
/// and the id of the line is made of the chat, the skill and that time.
async fn say_missing(
    state: &AppState,
    db: &PgPool,
    user: &str,
    session: &str,
    id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    let known: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT missing_since::text FROM skill_selections
          WHERE user_id = $1 AND skill_id = $2 ORDER BY scope FOR UPDATE",
    )
    .bind(user)
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if known.is_empty() {
        // The user has just taken the choice back.
        return Ok(());
    }
    let first = known.into_iter().flatten().next();
    let since: String = sqlx::query_scalar(
        "WITH mark AS (UPDATE skill_selections SET missing_since = COALESCE($3::timestamptz, now())
          WHERE user_id = $1 AND skill_id = $2 AND missing_since IS NULL)
         SELECT COALESCE($3::timestamptz, now())::text",
    )
    .bind(user)
    .bind(id)
    .bind(&first)
    .fetch_one(&mut *tx)
    .await?;
    if first.is_none() {
        sqlx::query(
            "INSERT INTO notifications (user_id, type, title, body, metadata)
             SELECT u.id, 'skill_unavailable', format('The skill \"%s\" is missing', $2::text),
                    'It is switched on under Skills but not available, so your chats, routines and channels go on without it. Set it to Automatic if you no longer need it.',
                    jsonb_build_object('skillId', $2::text)
               FROM users u WHERE u.id::text = $1",
        )
        .bind(user)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    let text = format!(
        "The skill \"{id}\" is switched on for this chat but is not available. The chat goes on without it. Set it to Automatic under Skills if you no longer need it."
    );
    let posted: Option<(String, String)> = sqlx::query_as(
        "INSERT INTO messages (id, session_id, role, content, metadata)
         SELECT md5(s.id::text || ' missing skill ' || $2 || ' ' || extract(epoch FROM $4::timestamptz))::uuid, s.id, 'system', $3,
                jsonb_build_object('missingSkill', $2::text)
           FROM sessions s WHERE s.id::text = $1
         ON CONFLICT DO NOTHING
         RETURNING id::text, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
    )
    .bind(session)
    .bind(id)
    .bind(&text)
    .bind(&since)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some((message, at)) = posted
        && let Some(gw) = state.gateway()
    {
        use octipus_agent::root_turn::{TurnEvent, TurnEventKind, turn_event_to_gateway};
        gw.hub().publish_event(turn_event_to_gateway(&TurnEvent {
            kind: TurnEventKind::StatusUpdate,
            session_id: session.to_owned(),
            user_id: user.to_owned(),
            data: json!({ "message": text, "messageId": message, "createdAt": at, "role": "system" }),
        }));
    }
    Ok(())
}

/// A skill of the database as it was before a change: who had it.
#[derive(sqlx::FromRow)]
pub(crate) struct Had {
    pub id: String,
    pub name: String,
    pub owner: Option<String>,
    pub org: Option<String>,
}

/// After a change that takes `skills` from people, in its transaction: the
/// choices of everybody who does not have one of them go, and who had it until
/// now gets one notification per skill that names it. Who lost it earlier hears
/// nothing: its name now is not theirs to know. `user` limits it to one person,
/// who had them all; `by` has done it to a skill of their own and knows.
///
/// Only for skills in the database. A mounted one can be back after the next
/// reload, so its choices stay and [`block`] goes on without it meanwhile.
///
/// # Errors
/// A write fails.
pub(crate) async fn drop_lost(
    tx: &mut PgConnection,
    skills: &[Had],
    user: Option<&str>,
    by: Option<&str>,
) -> Result<(), sqlx::Error> {
    let ids: Vec<&str> = skills.iter().map(|s| &*s.id).collect();
    let names: Vec<&str> = skills.iter().map(|s| &*s.name).collect();
    let owners: Vec<Option<&str>> = skills.iter().map(|s| s.owner.as_deref()).collect();
    let orgs: Vec<Option<&str>> = skills.iter().map(|s| s.org.as_deref()).collect();
    sqlx::query(
        "WITH gone AS (
           DELETE FROM skill_selections c USING unnest($1::text[], $2::text[], $5::text[], $6::text[]) AS k(id, name, owner, org)
            WHERE c.skill_id = k.id AND ($3::text IS NULL OR c.user_id = $3)
              AND NOT EXISTS (SELECT 1 FROM skills s WHERE s.id = k.id
                    AND (s.is_system OR s.user_id::text = c.user_id OR s.org_id IN
                         (SELECT m.org_id FROM org_members m WHERE m.user_id::text = c.user_id)))
           RETURNING c.user_id, c.mode, k.id, k.name, k.owner, k.org)
         INSERT INTO notifications (user_id, type, title, body, metadata)
         SELECT DISTINCT u.id, 'skill_unavailable',
                format('The skill \"%s\" is no longer available to you', gone.name),
                'You had switched it on under Skills. That choice is removed, and your chats go on without the skill.',
                jsonb_build_object('skillId', gone.id, 'skillName', gone.name)
           FROM gone JOIN users u ON u.id::text = gone.user_id
          WHERE gone.mode <> 'automatic' AND gone.user_id IS DISTINCT FROM $4
            AND ($3 IS NOT NULL OR gone.user_id = gone.owner OR EXISTS
                 (SELECT 1 FROM org_members m WHERE m.user_id = u.id AND m.org_id::text = gone.org))",
    )
    .bind(&ids)
    .bind(&names)
    .bind(user)
    .bind(by)
    .bind(&owners)
    .bind(&orgs)
    .execute(tx)
    .await?;
    Ok(())
}

/// [`drop_lost`] for a `user` who leaves the organization `org`, after they left.
///
/// # Errors
/// A read or a write fails.
pub(crate) async fn left_org(
    tx: &mut PgConnection,
    org: &str,
    user: &str,
) -> Result<(), sqlx::Error> {
    let skills: Vec<Had> = sqlx::query_as(
        "SELECT id, name, user_id::text AS owner, org_id::text AS org FROM skills
          WHERE org_id = $1::uuid",
    )
    .bind(org)
    .fetch_all(&mut *tx)
    .await?;
    drop_lost(tx, &skills, Some(user), None).await
}
