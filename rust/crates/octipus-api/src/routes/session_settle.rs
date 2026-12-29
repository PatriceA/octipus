//! The pull requests of a session (`/api/sessions/…/pull-requests`), with what
//! its settle actions did, and a personal workspace's choice of those actions
//! (`/api/me/workspaces/{id}/settle-actions`).

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_tools::session_prs::PullRequest;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::sessions::{
    SCOPED, assert_open, binds, find_scoped, has_scope, may_act, not_found, user_of,
};
use super::spaces::{Out, Refusal, done, iso};
use super::workspaces::body;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::session_settle;
use crate::workspace_project::{self, unauthenticated};

/// The most pull requests one session links.
const MAX_LINKS: i64 = 20;

fn link_json() -> String {
    format!(
        "json_build_object('id', p.id, 'sessionId', p.session_id, 'repo', p.repo, 'number', p.number,
          'url', 'https://github.com/' || p.repo || '/pull/' || p.number,
          'source', p.source, 'state', p.state, 'title', p.title, 'checkedAt', {},
          'checkError', p.check_error, 'mergeOutcome', p.merge_outcome)::text",
        iso("p.checked_at")
    )
}

fn parsed(rows: &[String]) -> Out<Vec<Value>> {
    rows.iter()
        .map(|r| {
            serde_json::from_str(r).map_err(|e| Refusal::Fail(Failure::internal(e.to_string())))
        })
        .collect()
}

fn refuse(status: StatusCode, why: &str) -> Refusal {
    Refusal::Reply(Reply::status(status, json!({ "error": why })))
}

/// Whether the caller owns the chat `id`; for writing also not in an archived
/// space. Whatever else is the same 404.
async fn own(state: &AppState, p: &Principal, id: &str) -> Out<()> {
    let user = user_of(p)?;
    let session = find_scoped(state.db()?, p, id).await?;
    if !may_act(session.as_ref(), &user.id) {
        return Err(not_found());
    }
    Ok(())
}

async fn links(db: &PgPool, session: &str) -> Out<Vec<Value>> {
    let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM session_pull_requests p WHERE p.session_id = $1::uuid
          ORDER BY p.created_at, p.id",
        link_json()
    )))
    .bind(session)
    .fetch_all(db)
    .await?;
    parsed(&rows)
}

/// `GET /api/sessions/pull-requests`: the links of the chats the session list
/// shows.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    done(
        async {
            user_of(&p)?;
            let (owner, ws, space) = binds(&p, false);
            let rows: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT {} FROM session_pull_requests p JOIN sessions s ON s.id = p.session_id
                  WHERE {SCOPED} ORDER BY p.created_at DESC, p.id LIMIT $1",
                link_json()
            )))
            .bind(500_i64)
            .bind(owner)
            .bind(ws)
            .bind(space)
            .fetch_all(state.db()?)
            .await?;
            Ok(Reply::ok(json!({ "pullRequests": parsed(&rows)? })))
        }
        .await,
    )
}

/// `GET /api/sessions/{id}/pull-requests`.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            own(&state, &p, &id).await?;
            let db = state.db()?;
            let log: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT json_build_object('action', l.action, 'outcome', l.outcome, 'detail', l.detail,
                        'at', {})::text
                   FROM session_settle_log l WHERE l.session_id = $1::uuid
                  ORDER BY l.created_at DESC, l.id LIMIT 50",
                iso("l.created_at")
            )))
            .bind(&id)
            .fetch_all(db)
            .await?;
            Ok(Reply::ok(json!({
                "pullRequests": links(db, &id).await?,
                "settleLog": parsed(&log)?,
            })))
        }
        .await,
    )
}

/// `POST /api/sessions/{id}/pull-requests` `{url}`: link it and ask GitHub
/// about it now. Linking one that is linked asks again.
pub(crate) async fn link(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let url = b
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::Validation("body".into()))?;
    done(
        async {
            own(&state, &p, &id).await?;
            assert_open(&p)?;
            let pr = PullRequest::parse(url).ok_or_else(|| {
                refuse(
                    StatusCode::BAD_REQUEST,
                    "Use the link of a pull request on GitHub, like https://github.com/owner/name/pull/12.",
                )
            })?;
            let db = state.db()?;
            let added: Option<String> = sqlx::query_scalar(
                "INSERT INTO session_pull_requests (session_id, repo, number, source, next_check_at)
                 SELECT $1::uuid, $2, $3, 'user', now() + interval '5 minutes'
                  WHERE (SELECT count(*) FROM session_pull_requests WHERE session_id = $1::uuid) < $4
                 ON CONFLICT DO NOTHING RETURNING id::text",
            )
            .bind(&id)
            .bind(&pr.repo)
            .bind(pr.number)
            .bind(MAX_LINKS)
            .fetch_optional(db)
            .await?;
            let link = match &added {
                Some(link) => link.clone(),
                None => sqlx::query_scalar(
                    "SELECT id::text FROM session_pull_requests
                      WHERE session_id = $1::uuid AND lower(repo) = lower($2) AND number = $3",
                )
                .bind(&id)
                .bind(&pr.repo)
                .bind(pr.number)
                .fetch_optional(db)
                .await?
                .ok_or_else(|| {
                    refuse(
                        StatusCode::BAD_REQUEST,
                        "This session already has 20 pull requests. Remove one first.",
                    )
                })?,
            };
            session_settle::check_now(&state, &link, added.is_some()).await?;
            Ok(Reply::ok(json!({ "pullRequests": links(db, &id).await? })))
        }
        .await,
    )
}

/// `DELETE /api/sessions/{id}/pull-requests/{pullRequestId}`.
pub(crate) async fn unlink(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, link)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            own(&state, &p, &id).await?;
            assert_open(&p)?;
            let db = state.db()?;
            let gone = is_uuid(&link)
                && sqlx::query(
                    "DELETE FROM session_pull_requests WHERE id = $1::uuid AND session_id = $2::uuid",
                )
                .bind(&link)
                .bind(&id)
                .execute(db)
                .await?
                .rows_affected()
                    > 0;
            if !gone {
                return Err(refuse(StatusCode::NOT_FOUND, "Pull request not linked"));
            }
            Ok(Reply::ok(json!({ "pullRequests": links(db, &id).await? })))
        }
        .await,
    )
}

async fn chosen(db: &PgPool, ws: &str) -> Result<Reply, Failure> {
    let (clean, stop): (bool, bool) = sqlx::query_as(
        "SELECT clean_worktrees, stop_processes FROM workspace_settle_actions WHERE workspace_id = $1::uuid",
    )
    .bind(ws)
    .fetch_optional(db)
    .await?
    .unwrap_or_default();
    Ok(Reply::ok(
        json!({ "cleanWorktrees": clean, "stopProcesses": stop }),
    ))
}

/// `GET /api/me/workspaces/{id}/settle-actions`.
pub(crate) async fn actions(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(unauthenticated());
    };
    let db = state.db()?;
    if !workspace_project::owned(db, &user.id, &id).await? {
        return Ok(workspace_project::not_found());
    }
    chosen(db, &id).await
}

/// `PUT /api/me/workspaces/{id}/settle-actions`
/// `{cleanWorktrees, stopProcesses}`.
pub(crate) async fn set_actions(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(unauthenticated());
    };
    // It removes folders and stops programs: more than chatting or reading.
    if !has_scope(&p, "api:write") {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "API token missing required scope \"api:write\"" }),
        ));
    }
    let b = body(&bytes)?;
    let flag = |name: &str| {
        b.get(name)
            .and_then(Value::as_bool)
            .ok_or_else(|| Failure::Validation("body".into()))
    };
    let (clean, stop) = (flag("cleanWorktrees")?, flag("stopProcesses")?);
    let db = state.db()?;
    if !workspace_project::owned(db, &user.id, &id).await? {
        return Ok(workspace_project::not_found());
    }
    sqlx::query(
        "INSERT INTO workspace_settle_actions (workspace_id, clean_worktrees, stop_processes)
         VALUES ($1::uuid, $2, $3)
         ON CONFLICT (workspace_id) DO UPDATE SET clean_worktrees = $2, stop_processes = $3, updated_at = now()",
    )
    .bind(&id)
    .bind(clean)
    .bind(stop)
    .execute(db)
    .await?;
    chosen(db, &id).await
}
