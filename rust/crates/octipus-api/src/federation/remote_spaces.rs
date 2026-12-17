//! Local pointer listing and host-backed refresh for the visitor REST API.

#[path = "remote_agent.rs"]
pub(crate) mod agent;
#[path = "remote_content.rs"]
mod content;
#[path = "remote_membership.rs"]
pub(super) mod membership;

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, get};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, FromRow, Row, postgres::PgRow};

use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::spaces::iso;
use crate::{AppState, NativeRoute};

use super::Visitor;
use super::link::LinkError;

struct RemoteSpace {
    id: String,
    host_instance_id: String,
    host_url: String,
    space_id: String,
    space_name: String,
    role: String,
    member_handle: String,
    agent_answers_when_addressed: bool,
    joined_at: String,
    left_at: Option<String>,
}

impl FromRow<'_, PgRow> for RemoteSpace {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            host_instance_id: row.try_get("host_instance_id")?,
            host_url: row.try_get("host_url")?,
            space_id: row.try_get("space_id")?,
            space_name: row.try_get("space_name")?,
            role: row.try_get("role")?,
            member_handle: row.try_get("member_handle")?,
            agent_answers_when_addressed: row.try_get("agent_answers_when_addressed")?,
            joined_at: row.try_get("joined_at")?,
            left_at: row.try_get("left_at")?,
        })
    }
}

impl RemoteSpace {
    fn columns() -> String {
        format!(
            "id::text, host_instance_id, host_url, space_id::text, space_name, role, member_handle,
             agent_answers_when_addressed, {} AS joined_at, {} AS left_at",
            iso("joined_at"),
            iso("left_at")
        )
    }

    fn view(&self, visitor: Option<&Visitor>) -> Value {
        // remote_spaces_host_chk constrains every stored id to ASCII base32.
        let host = &self.host_instance_id;
        let fingerprint = [&host[..7], &host[7..14], &host[14..20], &host[20..]].join("-");
        let link = if visitor.is_some_and(|v| v.link_up(host)) {
            "up"
        } else {
            "down"
        };
        json!({
            "id": self.id,
            "hostInstanceId": host,
            "hostBadge": format!("[B:{}]", &host[..12]),
            "hostFingerprint": fingerprint,
            "hostUrl": self.host_url,
            "spaceId": self.space_id,
            "spaceName": self.space_name,
            "role": self.role,
            "memberHandle": self.member_handle,
            "agentAnswersWhenAddressed": self.agent_answers_when_addressed,
            "joinedAt": self.joined_at,
            "leftAt": self.left_at,
            "link": link,
        })
    }
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Authentication required" }),
    )
}

fn not_found() -> Reply {
    Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Space not found", "code": "not_found" }),
    )
}

async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user else {
        return Ok(unauthenticated());
    };
    let rows = sqlx::query_as::<_, RemoteSpace>(AssertSqlSafe(format!(
        "SELECT {} FROM remote_spaces WHERE user_id = $1::uuid ORDER BY remote_spaces.joined_at",
        RemoteSpace::columns()
    )))
    .bind(user.id)
    .fetch_all(state.db()?)
    .await?;
    let (active, pending): (Vec<_>, Vec<_>) = rows.iter().partition(|row| row.left_at.is_none());
    let visitor = state.federation_visitor.get().map(Arc::as_ref);
    let views = |rows: Vec<&RemoteSpace>| {
        rows.into_iter()
            .map(|row| row.view(visitor))
            .collect::<Vec<_>>()
    };
    Ok(Reply::ok(
        json!({ "remoteSpaces": views(active), "pendingLeaves": views(pending) }),
    ))
}

async fn own(state: &AppState, user: &str, id: &str) -> Result<Option<RemoteSpace>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {} FROM remote_spaces WHERE id = $1::uuid AND user_id = $2::uuid AND left_at IS NULL",
        RemoteSpace::columns()
    )))
    .bind(id)
    .bind(user)
    .fetch_optional(state.db()?)
    .await?)
}

#[allow(clippy::needless_pass_by_value)]
fn host_error(err: LinkError) -> Reply {
    let status = match err.code.as_str() {
        "not_found" | "invite_invalid" => StatusCode::NOT_FOUND,
        "forbidden" | "forbidden_role" | "federation_off" | "post_refused" => StatusCode::FORBIDDEN,
        "bad_request" | "invalid_input" | "unsupported" => StatusCode::BAD_REQUEST,
        "conflict" | "stale" | "archived" => StatusCode::CONFLICT,
        "rate_limited" | "limit" | "busy" => StatusCode::TOO_MANY_REQUESTS,
        "too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    };
    Reply::status(status, json!({ "error": err.message, "code": err.code }))
}

fn space_info_fields(info: &Value) -> Option<(&str, &str)> {
    let name = info.get("name")?.as_str()?;
    let role = info.get("role")?.as_str()?;
    if !(1..=500).contains(&name.encode_utf16().count())
        || !matches!(role, "editor" | "commenter" | "viewer" | "guest")
        || !optional(info, "id", wire_uuid)
    {
        return None;
    }
    Some((name, role))
}

async fn refresh(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user else {
        return Ok(unauthenticated());
    };
    let Some(mut row) = own(&state, &user.id, &id).await? else {
        return Ok(not_found());
    };
    if !visiting(&state).await? {
        return Ok(federation_off());
    }
    let visitor = state.federation_visitor();
    let info = match visitor
        .read_space(
            &row.host_instance_id,
            &row.host_url,
            &row.space_id,
            &row.member_handle,
            "space.info",
        )
        .await
    {
        Ok(info) => info,
        Err(err) if err.code == "host_unreachable" => {
            let Some(current) = own(&state, &user.id, &id).await? else {
                return Ok(not_found());
            };
            return Ok(Reply::ok(
                json!({ "remoteSpace": current.view(Some(visitor)), "info": null, "refreshError": err.message }),
            ));
        }
        Err(err) => return Ok(host_error(err)),
    };
    let Some((name, role)) = space_info_fields(&info) else {
        return Ok(Reply::status(
            StatusCode::BAD_GATEWAY,
            json!({
                "error": "The host answered space.info with data this install does not accept",
                "code": "bad_answer",
            }),
        ));
    };
    if row.space_name != name || row.role != role {
        let updated = sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE remote_spaces SET space_name = $3, role = $4
             WHERE id = $1::uuid AND user_id = $2::uuid AND left_at IS NULL
             RETURNING {}",
            RemoteSpace::columns()
        )))
        .bind(id)
        .bind(&user.id)
        .bind(name)
        .bind(role)
        .fetch_optional(state.db()?)
        .await?;
        let Some(updated) = updated else {
            return Ok(not_found());
        };
        row = updated;
    }
    Ok(Reply::ok(
        json!({ "remoteSpace": row.view(Some(visitor)), "info": info }),
    ))
}

pub(super) async fn visiting(state: &AppState) -> Result<bool, Failure> {
    let settings = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("no native state"))?
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("no settings snapshot"))?;
    Ok(super::visits(&settings))
}

fn federation_off() -> Reply {
    Reply::status(
        StatusCode::FORBIDDEN,
        json!({
            "error": "This install does not join spaces on other installs (federation.mode)",
            "code": "federation_off",
        }),
    )
}

fn bad_answer(operation: &str) -> Reply {
    Reply::status(
        StatusCode::BAD_GATEWAY,
        json!({
            "error": format!("The host answered {operation} with data this install does not accept"),
            "code": "bad_answer",
        }),
    )
}

fn text_len(v: &Value, min: usize, max: usize) -> bool {
    v.as_str()
        .is_some_and(|s| (min..=max).contains(&s.encode_utf16().count()))
}

fn optional(v: &Value, key: &str, check: impl FnOnce(&Value) -> bool) -> bool {
    v.get(key).is_none_or(check)
}

fn wire_uuid(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        if !is_uuid(s) {
            return false;
        }
        let bytes = s.as_bytes();
        ((b'1'..=b'8').contains(&bytes[14])
            && matches!(bytes[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b'))
            || s == "00000000-0000-0000-0000-000000000000"
            || s.eq_ignore_ascii_case("ffffffff-ffff-ffff-ffff-ffffffffffff")
    })
}

fn host_rows(answer: &Value, key: &str, max: usize, check: impl Fn(&Value) -> bool) -> bool {
    answer
        .get(key)
        .and_then(Value::as_array)
        .is_some_and(|rows| rows.len() <= max && rows.iter().all(check))
}

fn room(row: &Value) -> bool {
    wire_uuid(&row["id"])
        && text_len(&row["title"], 0, 200)
        && optional(row, "visibility", |v| text_len(v, 0, 32))
        && optional(row, "createdBy", |v| v.is_null() || text_len(v, 0, 200))
        && optional(row, "unreadCount", |v| {
            v.as_f64()
                .is_some_and(|n| (0.0..=9_007_199_254_740_991.0).contains(&n) && n.fract() == 0.0)
        })
        && optional(row, "muted", Value::is_boolean)
}

fn member(row: &Value) -> bool {
    wire_uuid(&row["userId"])
        && text_len(&row["displayName"], 0, 200)
        && matches!(
            row["role"].as_str(),
            Some("owner" | "editor" | "commenter" | "viewer" | "guest")
        )
        && row["remote"].is_boolean()
        && optional(row, "instanceId", |v| v.is_null() || text_len(v, 0, 64))
}

fn note(row: &Value) -> bool {
    wire_uuid(&row["id"])
        && text_len(&row["title"], 0, 500)
        && text_len(&row["slug"], 0, 500)
        && text_len(&row["updatedAt"], 1, 64)
}

fn read_collection(
    operation: &'static str,
    key: &'static str,
    max: usize,
    check: fn(&Value) -> bool,
) -> MethodRouter<Arc<AppState>> {
    get(
        move |State(state): State<Arc<AppState>>,
              Extension(p): Extension<Principal>,
              Path(id): Path<String>| async move {
            let Some(user) = p.user else {
                return Ok(unauthenticated());
            };
            let Some(row) = own(&state, &user.id, &id).await? else {
                return Ok(not_found());
            };
            if !visiting(&state).await? {
                return Ok(federation_off());
            }
            let visitor = state.federation_visitor();
            let answer = visitor
                .read_space(
                    &row.host_instance_id,
                    &row.host_url,
                    &row.space_id,
                    &row.member_handle,
                    operation,
                )
                .await;
            Ok::<Reply, Failure>(match answer {
                Ok(answer) if host_rows(&answer, key, max, check) => Reply::ok(answer),
                Ok(_) => bad_answer(operation),
                Err(err) => host_error(err),
            })
        },
    )
}

pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |path| NativeRoute {
        method: "GET",
        path,
        group: Some("spaces"),
    };
    vec![
        (route("/api/remote-spaces"), get(list)),
        (route("/api/remote-spaces/{id}"), get(refresh)),
        (
            route("/api/remote-spaces/{id}/rooms"),
            read_collection("space.rooms", "rooms", 2_000, room),
        ),
        (
            route("/api/remote-spaces/{id}/members"),
            read_collection("space.members", "members", 10_000, member),
        ),
        (
            route("/api/remote-spaces/{id}/notes"),
            read_collection("note.list", "notes", 5_000, note),
        ),
    ]
    .into_iter()
    .chain(content::mount())
    .chain(membership::mount())
    .chain(agent::mount())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_collections_check_bounds_and_keep_optional_fields_typed() {
        let id = "f02ab21d-e9f1-4c0a-a59a-88a130b4f37f";
        let record = json!({ "id": id, "title": "Room", "createdBy": null, "unreadCount": 2 });
        assert!(host_rows(&json!({ "rooms": [record] }), "rooms", 1, room));
        assert!(!host_rows(&json!({ "rooms": [record] }), "rooms", 0, room));
        assert!(!room(
            &json!({ "id": id, "title": "Room", "unreadCount": -1 })
        ));
        assert!(!room(&json!({ "id": id, "title": "Room", "muted": null })));
        assert!(!room(&json!({ "id": id, "title": "😀".repeat(101) })));
    }

    #[test]
    fn space_info_rejects_host_owner_role_and_malformed_optional_id() {
        assert_eq!(
            space_info_fields(&json!({ "name": "Space", "role": "guest" })),
            Some(("Space", "guest"))
        );
        assert!(space_info_fields(&json!({ "name": "Space", "role": "owner" })).is_none());
        assert!(
            space_info_fields(&json!({ "name": "Space", "role": "guest", "id": null })).is_none()
        );
    }
}
