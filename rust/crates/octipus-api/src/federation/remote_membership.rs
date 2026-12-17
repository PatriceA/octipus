//! Visitor-side invite confirmation and durable leave delivery.
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, delete, post};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection};
use url::Url;

use super::{
    RemoteSpace, bad_answer, federation_off, host_error, not_found, optional, own,
    space_info_fields, text_len, unauthenticated, visiting, wire_uuid,
};
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::notes::body_object;
use crate::{AppState, NativeRoute};

struct Invite {
    origin: String,
    url: String,
    host: String,
    token: String,
}

fn invalid_link(code: &str, message: &str) -> Reply {
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({"code":code,"error":message}),
    )
}

fn parse_invite(raw: &str) -> Result<Invite, Reply> {
    let url =
        Url::parse(raw.trim()).map_err(|_| invalid_link("invalid_link", "That is not a link"))?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => {
            return Err(invalid_link(
                "invalid_link",
                "An invite link starts with https://",
            ));
        }
    };
    let Some((base, token)) = url
        .path()
        .strip_suffix('/')
        .unwrap_or(url.path())
        .rsplit_once("/join/")
        .filter(|(_, t)| {
            t.len() == 64
                && t.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    else {
        return Err(invalid_link(
            "invalid_link",
            "That is not an invite link (…/join/<token>)",
        ));
    };
    let fingerprint = url
        .fragment()
        .into_iter()
        .flat_map(|f| f.split('&'))
        .filter_map(|s| s.strip_prefix("octipus="))
        .find(|f| {
            !f.is_empty()
                && f.bytes()
                    .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
        });
    let Some(host) = fingerprint.filter(|f| f.len() == 26) else {
        return Err(invalid_link(
            "no_fingerprint",
            "This link carries no host fingerprint (#octipus=…): ask for the link to join from your own Octipus",
        ));
    };
    let origin = url.origin().ascii_serialization();
    let endpoint_origin = origin.split_once("://").map_or("", |(_, host)| host);
    let endpoint = format!(
        "{scheme}://{endpoint_origin}{}/federation",
        base.trim_end_matches('/')
    );
    Ok(Invite {
        origin,
        url: endpoint,
        host: host.into(),
        token: token.into(),
    })
}

async fn peer_lock(conn: &mut PgConnection, user: &str, host: &str) -> Result<(), Failure> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))")
        .bind(user)
        .bind(host)
        .execute(conn)
        .await?;
    Ok(())
}

async fn audit(
    conn: &mut PgConnection,
    user: &str,
    action: &str,
    row: &RemoteSpace,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, 'remote_space', $3, $4::jsonb)",
    )
    .bind(user)
    .bind(action)
    .bind(&row.id)
    .bind(
        json!({"instanceId":row.host_instance_id,"memberHandle":row.member_handle,
                 "spaceId":row.space_id,"role":row.role})
        .to_string(),
    )
    .execute(conn)
    .await?;
    Ok(())
}

async fn join(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let body = Value::Object(body_object(&body)?);
    if !text_len(&body["link"], 1, 2048) || !optional(&body, "confirm", Value::is_boolean) {
        return Err(Failure::Validation("body".into()));
    }
    let Some(user) = p.user else {
        return Ok(unauthenticated());
    };
    let confirm = body["confirm"] == true;
    let enabled = visiting(&state).await?;
    if confirm && !enabled {
        return Ok(federation_off());
    }
    let invite = match parse_invite(body["link"].as_str().unwrap_or_default()) {
        Ok(invite) => invite,
        Err(response) => return Ok(response),
    };
    if !confirm {
        let host = &invite.host;
        let fingerprint = [&host[..7], &host[7..14], &host[14..20], &host[20..]].join("-");
        return Ok(Reply::ok(json!({
            "visiting":enabled,
            "preview":{
                "origin":invite.origin,"hostUrl":invite.url,"hostInstanceId":host,
                "fingerprint":fingerprint,
                "badge":format!("[B:{}]", &host[..12]),
            },
        })));
    }
    let visitor = state.federation_visitor();
    let mut tx = state.db()?.begin().await?;
    peer_lock(&mut tx, &user.id, &invite.host).await?;
    let (answer, key) = match visitor
        .pool
        .join_space(
            &invite.host,
            &invite.url,
            &invite.token,
            &user.id,
            &user.username,
        )
        .await
    {
        Ok(answer) => answer,
        Err(err) => return Ok(host_error(err)),
    };
    let space = &answer["space"];
    let Some((name, role)) = space_info_fields(space).filter(|_| wire_uuid(&space["id"])) else {
        return Ok(bad_answer("space.join"));
    };
    let space_id = space["id"].as_str().unwrap_or_default();
    let handle = &answer["member"]["handle"];
    if !text_len(handle, 1, 200) {
        return Ok(bad_answer("space.join"));
    }
    let member = handle.as_str().unwrap_or_default();
    sqlx::query(
        "DELETE FROM remote_spaces WHERE user_id = $1::uuid AND host_instance_id = $2
           AND space_id = $3::uuid AND left_at IS NOT NULL",
    )
    .bind(&user.id)
    .bind(&invite.host)
    .bind(space_id)
    .execute(&mut *tx)
    .await?;
    let row: RemoteSpace = sqlx::query_as(AssertSqlSafe(format!(
        "INSERT INTO remote_spaces (user_id, host_instance_id, space_id, host_public_key, host_url,
            space_name, role, member_handle)
         VALUES ($1::uuid, $2, $3::uuid, $4, $5, $6, $7, $8)
         ON CONFLICT (user_id, host_instance_id, space_id) WHERE left_at IS NULL
         DO UPDATE SET host_public_key = EXCLUDED.host_public_key, host_url = EXCLUDED.host_url,
            space_name = EXCLUDED.space_name, role = EXCLUDED.role, member_handle = EXCLUDED.member_handle
         RETURNING {}", RemoteSpace::columns(),
    )))
    .bind(&user.id).bind(&invite.host).bind(space_id).bind(key).bind(&invite.url)
    .bind(name).bind(role).bind(member).fetch_one(&mut *tx).await?;
    audit(&mut tx, &user.id, "remote_space_joined", &row).await?;
    tx.commit().await?;
    if let Err(err) = update_retain(&state, &invite.host).await {
        tracing::warn!(%err, host = %invite.host, "Could not update pending federation leaves");
    }
    Ok(Reply::status(
        StatusCode::CREATED,
        json!({"remoteSpace":row.view(Some(visitor))}),
    ))
}

async fn leave(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user else {
        return Ok(unauthenticated());
    };
    let Some(row) = own(&state, &user.id, &id).await? else {
        return Ok(not_found());
    };
    let db = state.db()?;
    let mut tx = db.begin().await?;
    peer_lock(&mut tx, &user.id, &row.host_instance_id).await?;
    let tomb: Option<RemoteSpace> = sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE remote_spaces SET left_at = now()
         WHERE id = $1::uuid AND user_id = $2::uuid AND left_at IS NULL RETURNING {}",
        RemoteSpace::columns(),
    )))
    .bind(&id)
    .bind(&user.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(tomb) = tomb else {
        return Ok(not_found());
    };
    audit(&mut tx, &user.id, "remote_space_left", &tomb).await?;
    tx.commit().await?;
    state.federation_visitor().forget_space(&tomb.id);
    deliver(&state, &tomb.host_instance_id).await?;
    let pending = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM remote_spaces WHERE id = $1::uuid AND left_at IS NOT NULL)",
    )
    .bind(&tomb.id)
    .fetch_one(db)
    .await?;
    Ok(Reply::ok(json!({"left":true,"pending":pending})))
}

async fn update_retain(state: &Arc<AppState>, host: &str) -> Result<(), Failure> {
    let url: Option<String> = sqlx::query_scalar(
        "SELECT host_url FROM remote_spaces WHERE host_instance_id = $1 AND left_at IS NOT NULL LIMIT 1",
    ).bind(host).fetch_optional(state.db()?).await?;
    let url = if visiting(state).await? { url } else { None };
    state
        .federation_visitor()
        .retain_departures(host, url.as_deref());
    Ok(())
}

pub(crate) async fn deliver(state: &Arc<AppState>, host: &str) -> Result<(), Failure> {
    if !visiting(state).await? {
        return Ok(());
    }
    let db = state.db()?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, user_id::text FROM remote_spaces WHERE host_instance_id = $1 AND left_at IS NOT NULL",
    ).bind(host).fetch_all(db).await?;
    for (id, user) in rows {
        let mut tx = db.begin().await?;
        peer_lock(&mut tx, &user, host).await?;
        let row: Option<RemoteSpace> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT {} FROM remote_spaces WHERE id = $1::uuid AND left_at IS NOT NULL",
            RemoteSpace::columns(),
        )))
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            continue;
        };
        let response = state
            .federation_visitor()
            .read_space(
                host,
                &row.host_url,
                &row.space_id,
                &row.member_handle,
                "space.leave",
            )
            .await;
        if let Err(err) = response
            && err.code != "not_found"
        {
            tracing::warn!(code = %err.code, %host, %id, "Federation leave delivery is pending");
            if matches!(
                err.code.as_str(),
                "host_unreachable" | "link_closed" | "timeout"
            ) {
                break;
            }
            continue;
        }
        sqlx::query("DELETE FROM remote_spaces WHERE id = $1::uuid AND left_at IS NOT NULL")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    update_retain(state, host).await
}

pub(crate) async fn load_departures(state: &Arc<AppState>) -> Result<(), Failure> {
    if !visiting(state).await? {
        return Ok(());
    }
    let hosts: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT host_instance_id FROM remote_spaces WHERE left_at IS NOT NULL",
    )
    .fetch_all(state.db()?)
    .await?;
    for host in hosts {
        update_retain(state, &host).await?;
    }
    Ok(())
}

pub(super) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("spaces"),
    };
    vec![
        (route("POST", "/api/remote-spaces/join"), post(join)),
        (route("DELETE", "/api/remote-spaces/{id}"), delete(leave)),
    ]
}
