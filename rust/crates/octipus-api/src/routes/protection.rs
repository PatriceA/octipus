//! `PUT /api/protection/{entity}/{id}` (src/api/routes/protection.ts):
//! `setProtectionLevel(contentRepos(principal), entity, id, level, 'person')`
//! (src/core/protection/levels.ts) over the four content tables.
//!
//! Native-safe (consistency audit, docs/handoffs/90cc9997.md): no Node cache
//! holds a content row's level. Both scopes are served here: the personal
//! door (owner plus the personal workspace rule, never the admin by-id read)
//! and a space's (`spaceScope.shared`: the space's rows, none for a guest;
//! the write needs the `write` grant of `assertSpaceCan`).

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::cases::owner;
use super::notes::body_object;
use super::spaces::{self, Membership};
use crate::AppState;
use crate::pipeline::auth::Workspace;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

/// `PROTECTED_ENTITIES` and the table each one is stored in.
const ENTITIES: [(&str, &str); 4] = [
    ("document", "documents"),
    ("case", "cases"),
    ("record", "records"),
    ("mail", "mail_messages"),
];

/// `UNCLEAR_PROTECTION_LEVEL`.
const UNCLEAR: i64 = 4;

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

/// The scope's row filter on alias `t`: `$1` user id, `$2` workspace id.
fn rows(principal: &Principal, table: &str) -> String {
    match &principal.workspace {
        Some(Workspace::Shared { role, .. }) if role == "guest" => {
            "t.workspace_id = $2::uuid AND FALSE".into()
        }
        Some(Workspace::Shared { .. }) => {
            "t.workspace_id = $2::uuid AND $1::uuid IS NOT NULL".into()
        }
        // `findInScope`: the owner always, even for an admin ($3 false).
        // `documents.user_id` is text.
        _ if table == "documents" => owner("t")
            .replace("$3", "false")
            .replace("t.user_id = $1::uuid", "t.user_id = $1"),
        _ => owner("t").replace("$3", "false"),
    }
}

/// `scope.can('write')` (`assertSpaceCan`): the personal scope allows
/// everything; a refusal is the `SpaceError` reply.
fn refused(principal: &Principal) -> Result<Option<Reply>, Failure> {
    let Some(Workspace::Shared { role, archived, .. }) = &principal.workspace else {
        return Ok(None);
    };
    let out: spaces::Out<()> = if *archived {
        spaces::refuse("archived", "This space is archived")
    } else {
        spaces::require_can(
            Some(Membership {
                role: role.clone(),
                scope: None,
                remote: None,
            }),
            "write",
        )
        .map(|_| ())
    };
    match out {
        Ok(()) => Ok(None),
        Err(e) => spaces::done(Err(e)).map(Some),
    }
}

/// The stored level of a row the scope reaches: `None` when it does not
/// reach it, `Some(None)` for unclear.
async fn stored(
    db: &PgPool,
    table: &str,
    filter: &str,
    user: &str,
    ws: Option<&str>,
    id: &str,
) -> Result<Option<Option<i64>>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT t.protection_level::int8 FROM {table} t WHERE t.id = $3::uuid AND {filter} LIMIT 1"
    )))
    .bind(user)
    .bind(ws)
    .bind(id)
    .fetch_optional(db)
    .await?)
}

fn effective(level: Option<i64>) -> i64 {
    level.filter(|l| (1..=4).contains(l)).unwrap_or(UNCLEAR)
}

/// `PUT /api/protection/{entity}/{id}`.
pub(crate) async fn set_level(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((entity, id)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    // The route schema first: `entity` one of the four, `id` at most 64
    // characters, `level` an integer 1..4 or null.
    let table = ENTITIES
        .iter()
        .find(|(e, _)| *e == entity)
        .map(|(_, t)| *t)
        .ok_or_else(|| Failure::Validation("params".into()))?;
    if id.encode_utf16().count() > 64 {
        return Err(Failure::Validation("params".into()));
    }
    let b = body_object(&bytes)?;
    let level = match b.get("level") {
        Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && (1.0..=4.0).contains(&f) =>
            {
                #[allow(clippy::cast_possible_truncation)]
                Some(f as i64)
            }
            _ => return Err(Failure::Validation("body".into())),
        },
        _ => return Err(Failure::Validation("body".into())),
    };
    let Some(user) = principal.user.as_ref() else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let ws = match &principal.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    let db = state.db()?;
    let filter = rows(&principal, table);
    let Some(from) = stored(db, table, &filter, &user.id, ws, &id).await? else {
        return Ok(error(StatusCode::NOT_FOUND, "Not found"));
    };
    if let Some(r) = refused(&principal)? {
        return Ok(r);
    }
    // Documents carry no `updated_at`.
    let touch = if table == "documents" {
        ""
    } else {
        ", updated_at = now()"
    };
    let written = sqlx::query(AssertSqlSafe(format!(
        "UPDATE {table} t SET protection_level = $4::int2{touch} WHERE t.id = $3::uuid AND {filter}"
    )))
    .bind(&user.id)
    .bind(ws)
    .bind(&id)
    .bind(level)
    .execute(db)
    .await?
    .rows_affected();
    if written == 0 {
        // Gone meanwhile (a person's write has no raise-only condition).
        return Ok(error(StatusCode::NOT_FOUND, "Not found"));
    }
    if table == "documents" {
        // The embedding model may be allowed to read it now.
        sqlx::query(
            "UPDATE index_backlog SET metadata = metadata - 'refused'
              WHERE kind = 'document' AND source_id = $1::uuid::text",
        )
        .bind(&id)
        .execute(db)
        .await?;
    }
    Ok(Reply::ok(json!({
        "entity": entity,
        "id": id,
        "from": effective(from),
        "level": level,
        "effective": effective(level),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_level_defaults_to_unclear() {
        assert_eq!(effective(None), 4);
        assert_eq!(effective(Some(2)), 2);
        assert_eq!(effective(Some(0)), 4);
    }

    #[test]
    fn personal_rows_never_skip_the_owner() {
        let p = Principal::ANONYMOUS;
        let sql = rows(&p, "cases");
        assert!(sql.contains("(false OR t.user_id = $1::uuid)"), "{sql}");
        let sql = rows(&p, "documents");
        assert!(sql.contains("(false OR t.user_id = $1)"), "{sql}");
    }
}
