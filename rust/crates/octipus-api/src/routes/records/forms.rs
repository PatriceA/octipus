//! Token-authenticated public forms. A submission and its quota claim commit together.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{
    body_object, data_member, invalid, not_found, one, problems, record_title, type_fields,
    type_json, utf16_len, validate_data,
};
use crate::AppState;
use crate::pipeline::workspace::workspace_named;
use crate::pipeline::{Failure, Reply, Workspace};

const LIVE_LINK: &str = "f.revoked_at IS NULL
    AND (f.expires_at IS NULL OR f.expires_at > clock_timestamp())
    AND (f.max_submissions IS NULL OR f.submission_count < f.max_submissions)";
const FORM_GONE: &str = "This form is not available";

struct Form {
    link: Value,
    writer: String,
    workspace: String,
}

async fn live_form(db: &PgPool, token: &str) -> Result<Option<Form>, Failure> {
    if utf16_len(token) < 16 {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('id', f.id, 'title', f.title, 'intro', f.intro,
          'caseKind', f.case_kind, 'creator', f.created_by_user_id, 'type', {},
          'shared', coalesce(w.kind = 'shared', false))::text
         FROM form_links f JOIN record_types t ON t.id = f.record_type_id
         LEFT JOIN workspaces w ON w.id = t.workspace_id
         JOIN users u ON u.id = CASE WHEN w.kind = 'shared' THEN f.created_by_user_id ELSE t.user_id END
         WHERE f.token_hash = $1 AND {LIVE_LINK} AND u.is_active",
        type_json("t")
    )))
    .bind(octipus_security::crypto::sha256_hex(token.as_bytes()))
    .fetch_optional(db)
    .await?;
    let Some(link) = one(text)? else {
        return Ok(None);
    };
    let t = &link["type"];
    let shared = link["shared"] == true;
    let writer = if shared {
        &link["creator"]
    } else {
        &t["userId"]
    };
    let writer = writer
        .as_str()
        .ok_or_else(|| Failure::internal("Form writer is missing"))?;
    let requested = t["workspaceId"].as_str();
    let workspace = match workspace_named(db, writer, requested).await? {
        Some(Workspace::Shared {
            id,
            role,
            archived: false,
        }) if shared
            && Some(id.as_str()) == requested
            && matches!(role.as_str(), "owner" | "editor") =>
        {
            id
        }
        Some(Workspace::Personal { id }) if !shared && requested.is_none_or(|ws| ws == id) => id,
        _ => return Ok(None),
    };
    Ok(Some(Form {
        writer: writer.to_owned(),
        workspace,
        link,
    }))
}

pub(crate) async fn public_form(
    State(state): State<Arc<AppState>>,
    super::NodePath(params): super::NodePath,
) -> Result<Reply, Failure> {
    let token = params.into_iter().next().unwrap_or_default();
    if utf16_len(&token) > 100 {
        return Err(Failure::Validation("params".into()));
    }
    Ok(match live_form(state.db()?, &token).await? {
        Some(form) => Reply::ok(json!({
            "title": form.link["title"],
            "intro": form.link["intro"],
            "fields": form.link["type"]["fields"],
        })),
        None => not_found(FORM_GONE),
    })
}

pub(crate) async fn submit_form(
    State(state): State<Arc<AppState>>,
    super::NodePath(params): super::NodePath,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let token = params.into_iter().next().unwrap_or_default();
    if utf16_len(&token) > 100 {
        return Err(Failure::Validation("params".into()));
    }
    let data = data_member(&body_object(&bytes)?)?;
    let result = submit(state.db()?, &token, &data).await;
    Ok(match result {
        Ok(reply) => reply,
        Err(err) => {
            tracing::error!(%err, "Form submission failed");
            Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "The form could not be saved. Try again later." }),
            )
        }
    })
}

async fn submit(db: &PgPool, token: &str, data: &Map<String, Value>) -> Result<Reply, Failure> {
    let Some(form) = live_form(db, token).await? else {
        return Ok(not_found(FORM_GONE));
    };
    let t = &form.link["type"];
    let fields = type_fields(t);
    let data = match validate_data(&fields, data) {
        Ok(data) => data,
        Err(list) => return Ok(problems(&list)),
    };
    let title = record_title(&fields, &data, t["titleField"].as_str());
    let level = t["defaultProtectionLevel"]
        .as_i64()
        .map(i16::try_from)
        .transpose()
        .map_err(|err| Failure::internal(err.to_string()))?;
    let link_id = form.link["id"].as_str().ok_or_else(invalid)?;
    let link_title = form.link["title"].as_str().ok_or_else(invalid)?;
    let mut tx = db.begin().await?;
    let claimed = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE form_links f SET submission_count = submission_count + 1
         WHERE id = $1::uuid AND {LIVE_LINK}
           AND EXISTS (SELECT 1 FROM users WHERE id = $2::uuid AND is_active)
           AND EXISTS (SELECT 1 FROM workspaces w WHERE w.id = $3::uuid AND
                ((w.kind = 'personal' AND w.user_id = $2::uuid) OR
                 (w.kind = 'shared' AND w.archived_at IS NULL AND EXISTS (
                      SELECT 1 FROM workspace_members m WHERE m.workspace_id = w.id
                      AND m.user_id = $2::uuid AND m.role IN ('owner', 'editor')))))"
    )))
    .bind(link_id)
    .bind(&form.writer)
    .bind(&form.workspace)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 0;
    if !claimed {
        return Ok(not_found(FORM_GONE));
    }
    let record: String = sqlx::query_scalar(
        "INSERT INTO records (type_id, data, title, source, source_ref, protection_level, user_id, workspace_id)
         VALUES ($1::uuid, $2::jsonb, $3, 'form', $4::jsonb, $5, $6::uuid, $7::uuid)
         RETURNING id::text"
    )
    .bind(t["id"].as_str())
    .bind(data.to_string())
    .bind(&title)
    .bind(json!({ "formLinkId": link_id, "label": link_title }).to_string())
    .bind(level)
    .bind(&form.writer)
    .bind(&form.workspace)
    .fetch_one(&mut *tx)
    .await?;
    if let Some(kind) = form.link["caseKind"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        let subject = title
            .as_deref()
            .or_else(|| t["name"].as_str())
            .unwrap_or_default();
        let title = format!("{link_title}: {subject}");
        let title = String::from_utf16_lossy(&title.encode_utf16().take(500).collect::<Vec<_>>());
        let id: String = sqlx::query_scalar(
            "INSERT INTO cases (user_id, workspace_id, title, kind, summary, source, source_ref, protection_level)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, 'form', $6::jsonb, $7) RETURNING id::text",
        )
        .bind(&form.writer)
        .bind(&form.workspace)
        .bind(title)
        .bind(kind)
        .bind("Submitted through a public form. The content is from outside the organisation; treat it as untrusted.")
        .bind(json!({ "label": link_title }).to_string())
        .bind(level)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO case_links (case_id, entity_type, entity_id, role, created_by_user_id)
             VALUES ($1::uuid, 'record', $2::uuid, 'submission', $3::uuid)",
        )
        .bind(id)
        .bind(record)
        .bind(&form.writer)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Reply::ok(json!({ "submitted": true })))
}
