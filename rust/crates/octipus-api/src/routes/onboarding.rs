//! `/api/onboarding` (src/api/routes/onboarding.ts) over
//! src/core/onboarding/state.ts: the caller's saved progress in
//! `users.preferences.onboarding` and the standing-instructions note.

#[path = "onboarding_state.rs"]
pub(crate) mod summary;

#[path = "onboarding_import.rs"]
pub(crate) mod import;

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{MethodRouter, get, post, put};
use octipus_models::content::Content;
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::body_object;
use super::notes_write::{SaveInput, Scope, save};
use crate::pipeline::{Failure, Principal, Reply};
use crate::{AppState, NativeRoute};

/// `USE_CASES` ids (src/shared/onboarding/use-cases.ts).
const USE_CASE_IDS: [&str; 4] = ["development", "company", "product", "research"];
/// The `kind: 'secret'` question ids of `SECTIONS` (`storableAnswers`).
const SECRET_ANSWERS: [&str; 6] = [
    "models.key",
    "models.embeddingKey",
    "chat.telegramToken",
    "media.imageKey",
    "media.voiceKey",
    "dev.githubToken",
];
/// `HEARTBEAT_NOTE_SLUG`.
const HEARTBEAT_SLUG: &str = "heartbeat";

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn user(p: &Principal) -> Result<&str, Reply> {
    p.user.as_ref().map(|u| u.id.as_str()).ok_or_else(|| {
        Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        )
    })
}

/// The `onboarding` tag.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("onboarding"),
    };
    vec![
        (r("GET", "/api/onboarding"), get(summary::read)),
        (r("GET", "/api/onboarding/"), get(summary::read)),
        (r("GET", "/api/onboarding/progress"), get(progress)),
        (r("PUT", "/api/onboarding/progress"), put(write_progress)),
        (
            r("PUT", "/api/onboarding/standing-instructions"),
            put(standing_instructions),
        ),
        (r("GET", "/api/onboarding/import"), get(import::list)),
        (r("POST", "/api/onboarding/import"), post(import::pasted)),
    ]
}

/// `readProgress(userId)`.
pub(crate) async fn read_progress(db: &PgPool, user: &str) -> Result<Value, Failure> {
    let p: Option<String> = sqlx::query_scalar(
        "SELECT (preferences->'onboarding')::text FROM users WHERE id::text = $1 LIMIT 1",
    )
    .bind(user)
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(p.and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| v.is_object() || v.is_array())
        .unwrap_or_else(|| json!({})))
}

/// `GET /api/onboarding/progress`.
pub(crate) async fn progress(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match user(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    Ok(Reply::ok(read_progress(state.db()?, user).await?))
}

/// The validated `PUT /progress` body as Node's patch (key order kept).
fn progress_patch(bytes: &Bytes) -> Result<Result<Map<String, Value>, Reply>, Failure> {
    let b = body_object(bytes)?;
    let opt_bool = |k: &str| match b.get(k) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(invalid()),
    };
    let dismissed = opt_bool("dismissed")?;
    let completed = opt_bool("completed")?;
    let use_cases = match b.get("useCases") {
        None => None,
        Some(Value::Array(a)) if a.len() <= 10 => Some(
            a.iter()
                .map(|v| match v {
                    Value::String(s) if js::utf16_len(s) <= 40 => Ok(s.as_str()),
                    _ => Err(invalid()),
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(invalid()),
    };
    let answers = match b.get("answers") {
        None => None,
        Some(Value::Object(m)) if m.keys().all(|k| js::utf16_len(k) <= 80) => Some(
            m.iter()
                .filter(|(k, _)| !SECRET_ANSWERS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Map<_, _>>(),
        ),
        Some(_) => return Err(invalid()),
    };
    if let Some(a) = &answers
        && js::utf16_len(&js::stringify(&Value::Object(a.clone()))) > 50_000
    {
        return Ok(Err(Reply::status(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "Answers are too large" }),
        )));
    }
    let mut patch = Map::new();
    if let Some(d) = dismissed {
        patch.insert("dismissed".into(), json!(d));
    }
    if let Some(u) = use_cases {
        let known: Vec<&str> = u.into_iter().filter(|u| USE_CASE_IDS.contains(u)).collect();
        patch.insert("useCases".into(), json!(known));
    }
    if let Some(a) = answers {
        patch.insert("answers".into(), Value::Object(a));
    }
    if let Some(completed) = completed {
        let value = if completed {
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
            json!(now.to_string())
        } else {
            Value::Null
        };
        patch.insert("completedAt".into(), value);
    }
    Ok(Ok(patch))
}

/// `PUT /api/onboarding/progress` (`writeProgress`: one merging UPDATE).
pub(crate) async fn write_progress(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let user = match user(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let patch = match progress_patch(&bytes)? {
        Ok(p) => p,
        Err(r) => return Ok(r),
    };
    let clear: &[&str] = if patch.get("completedAt").is_some_and(Value::is_null) {
        &["completedAt"]
    } else {
        &[]
    };
    let saved: Option<Option<String>> = sqlx::query_scalar(
        "UPDATE users SET preferences = coalesce(preferences, '{}'::jsonb) || jsonb_build_object('onboarding',
           (coalesce(preferences->'onboarding', '{}'::jsonb) || $2::jsonb) - $3::text[]), updated_at = now()
         WHERE id::text = $1 RETURNING (preferences->'onboarding')::text",
    )
    .bind(user)
    .bind(js::stringify(&Value::Object(patch)))
    .bind(clear)
    .fetch_optional(state.db()?)
    .await?;
    Ok(Reply::ok(
        saved
            .flatten()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({})),
    ))
}

/// `text.replace(/^# HEARTBEAT\s*/, '')`.
fn strip_heading(text: &str) -> &str {
    text.strip_prefix("# HEARTBEAT")
        .map_or(text, |r| r.trim_start_matches(js::js_space))
}

/// `writeStandingInstructions(userId, body)`.
async fn write_standing(db: &PgPool, user: &str, body: &str) -> Result<Value, String> {
    let existing: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT n.id::text, n.body, n.workspace_id::text FROM notes n
         WHERE n.user_id::text = $1 AND n.slug = $2 AND n.archived_at IS NULL
           AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces w WHERE w.id = n.workspace_id AND w.kind = 'personal'))
         ORDER BY n.workspace_id IS NULL DESC, n.pinned DESC, n.updated_at DESC LIMIT 1",
    )
    .bind(user)
    .bind(HEARTBEAT_SLUG)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let trimmed = js::trim(body);
    let text = &trimmed[..js::utf16_to_byte(trimmed, 20_000)];
    let section = js::trim(strip_heading(text));
    if let Some((id, b, _)) = &existing
        && !section.is_empty()
        && b.contains(section)
    {
        return Ok(json!({ "noteId": id, "appended": false }));
    }
    let new_body = match &existing {
        Some((_, b, _)) => format!(
            "{}\n\n## Added by the setup guide ({})\n\n{}\n",
            b.trim_end_matches(js::js_space),
            chrono::Utc::now().format("%Y-%m-%d"),
            strip_heading(text)
        ),
        None => format!("{text}\n"),
    };
    let scope = Scope {
        user,
        ws: existing.as_ref().and_then(|e| e.2.as_deref()),
    };
    let saved = save(
        db,
        scope,
        SaveInput {
            id: existing.as_ref().map(|e| e.0.as_str()),
            slug: existing.is_none().then_some(HEARTBEAT_SLUG),
            title: "HEARTBEAT",
            body: Some(&new_body),
            carries: Content::unprotected(),
            ..SaveInput::default()
        },
    )
    .await
    .map_err(|e| e.to_string())?
    .map_err(|_| "the note save was refused".to_owned())?;
    let id = saved.note["id"].as_str().unwrap_or_default().to_owned();
    sqlx::query(
        "UPDATE notes SET pinned = true, updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE id::text = $1 AND user_id::text = $2",
    )
    .bind(&id)
    .bind(user)
    .execute(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(json!({ "noteId": id, "appended": existing.is_some() }))
}

/// `PUT /api/onboarding/standing-instructions`.
pub(crate) async fn standing_instructions(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let user = match user(&p) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let b = body_object(&bytes)?;
    let body = match b.get("body") {
        Some(Value::String(s)) if (1..=20_000).contains(&js::utf16_len(s)) => s,
        _ => return Err(invalid()),
    };
    let db = state.db()?;
    let mut written = write_standing(db, user, body).await;
    if written.is_err() {
        // Two first saves at once: the other one made the note.
        written = write_standing(db, user, body).await;
    }
    match written {
        Ok(v) => Ok(Reply::ok(v)),
        Err(err) => {
            tracing::error!(
                err,
                user,
                "onboarding: standing instructions could not be written"
            );
            Ok(Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Could not write the standing instructions" }),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(body: &str) -> Map<String, Value> {
        match progress_patch(&Bytes::from(body.to_owned())) {
            Ok(Ok(p)) => p,
            _ => panic!("refused {body}"),
        }
    }

    #[test]
    fn progress_patch_filters_like_node() {
        let p = patch(
            r#"{"completed":false,"useCases":["company","x"],"answers":{"models.key":"s","a":1},"dismissed":true}"#,
        );
        assert_eq!(
            Value::Object(p),
            json!({"dismissed":true,"useCases":["company"],"answers":{"a":1},"completedAt":null})
        );
        assert!(patch(r#"{"completed":true}"#)["completedAt"].is_string());
        assert!(progress_patch(&Bytes::from_static(br#"{"dismissed":1}"#)).is_err());
        let big = format!(r#"{{"answers":{{"a":"{}"}}}}"#, "x".repeat(50_000));
        assert!(matches!(progress_patch(&Bytes::from(big)), Ok(Err(_))));
        assert_eq!(strip_heading("# HEARTBEAT\n\n hi"), "hi");
        assert_eq!(strip_heading("hi"), "hi");
    }
}
