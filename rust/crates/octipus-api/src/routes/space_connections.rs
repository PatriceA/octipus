//! The connections of a shared space (`/api/spaces/{id}/connections`): MCP
//! servers that the agents of its members may use through this install, to
//! read or to propose changes ([`super::space_changes`]).
//!
//! What a connection runs or reaches is set by an administrator who is an
//! owner of the space, because it acts with the rights of this machine. It is
//! kept encrypted and no answer contains it. Every tool is blocked until an
//! owner releases it; the server's own claim that a tool only reads is shown
//! and changes nothing. Changes need a person who is signed in.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use octipus_models::js;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::spaces::{
    Out, Refusal, Sp, actor, audit, boolean, done, invalid, literal, object, refuse,
    require_member, string,
};
use crate::AppState;
use crate::connection_changes::{runner, stop_open};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};
use crate::space_bridge::{self, Mode, Offered, Release, Row, Trouble};

const MAX_CONNECTIONS: i64 = 20;
/// Of a tool's definition, as an owner reads it.
const MAX_DEFINITION_BYTES: usize = 64 * 1024;

// ── who may ──────────────────────────────────────────────────────────────

/// A change is made by a person who is signed in here: no API token, no
/// administrator acting as somebody else, no other site.
pub(crate) fn in_person(sp: &Sp<'_>, p: &Principal, headers: &HeaderMap) -> Out<String> {
    let user = actor(p)?;
    if !p.is_in_person_write() {
        return Err(Refusal::Reply(Reply::status(
            StatusCode::FORBIDDEN,
            json!({
                "error": "This needs a person who is signed in: no API token, program or administrator acting for somebody",
                "code": "in_person_required",
            }),
        )));
    }
    match super::plugins::cross_site_denied(headers, &sp.settings().cors_origins) {
        Some(reply) => Err(Refusal::Reply(reply)),
        None => Ok(user),
    }
}

/// [`in_person`], as an owner of the space.
async fn owner(sp: &Sp<'_>, p: &Principal, headers: &HeaderMap, ws: &str) -> Out<String> {
    let user = in_person(sp, p, headers)?;
    require_member(sp, &user, ws, "manage_space").await?;
    Ok(user)
}

/// [`owner`], as an administrator: only they decide what this machine runs or
/// reaches.
async fn installer(sp: &Sp<'_>, p: &Principal, headers: &HeaderMap, ws: &str) -> Out<String> {
    let user = owner(sp, p, headers, ws).await?;
    if !p.is_admin() {
        return refuse(
            "forbidden_role",
            "Only an administrator of this Octipus who is also an owner of the space can set what a connection runs or reaches",
        );
    }
    Ok(user)
}

async fn find(sp: &Sp<'_>, ws: &str, id: &str) -> Out<Row> {
    let row = if is_uuid(id) {
        space_bridge::row(sp.db, id).await?
    } else {
        None
    };
    match row.filter(|r| r.workspace_id.eq_ignore_ascii_case(ws)) {
        Some(row) => Ok(row),
        None => refuse("not_found", "Connection not found"),
    }
}

// ── bodies ───────────────────────────────────────────────────────────────

fn name(b: &Map<String, Value>, required: bool) -> Out<Option<String>> {
    let Some(name) = string(b, "name", (1, 80), required)? else {
        return Ok(None);
    };
    let name = js::trim(name);
    if name.is_empty() || name.chars().any(char::is_control) {
        return refuse("invalid_input", "Give the connection a name of one line");
    }
    Ok(Some(name.to_owned()))
}

fn number(b: &Map<String, Value>, key: &str, range: (i64, i64)) -> Out<Option<i32>> {
    match b.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_i64()
            .filter(|n| (range.0..=range.1).contains(n))
            .and_then(|n| i32::try_from(n).ok())
            .map(Some)
            .ok_or_else(invalid),
    }
}

fn level(b: &Map<String, Value>) -> Out<Option<i32>> {
    number(b, "protectionLevel", (1, 4))
}

fn timeout(b: &Map<String, Value>) -> Out<Option<i32>> {
    number(b, "callTimeoutSeconds", (5, 600))
}

fn change_ttl(b: &Map<String, Value>) -> Out<Option<i32>> {
    number(b, "changeTtlHours", (1, 720))
}

/// A map of strings (`env`, `headers`), at most 50 entries.
fn strings(b: &Map<String, Value>, key: &str) -> Out<Map<String, Value>> {
    match b.get(key) {
        None => Ok(Map::new()),
        Some(Value::Object(m)) if m.len() <= 50 && m.values().all(Value::is_string) => {
            Ok(m.clone())
        }
        _ => Err(invalid()),
    }
}

/// What a connection runs (`stdio`) or reaches (`http`): the transport, and
/// the rest as it is stored.
fn endpoint(b: &Map<String, Value>) -> Out<(&'static str, Value)> {
    let Some(Value::Object(e)) = b.get("endpoint") else {
        return Err(invalid());
    };
    let only = |keys: &[&str]| {
        if e.keys()
            .all(|k| k == "transport" || keys.contains(&k.as_str()))
        {
            Ok(())
        } else {
            Err(invalid())
        }
    };
    if literal(e, "transport", &["stdio", "http"], true)? == Some("stdio") {
        only(&["command", "args", "env"])?;
        let command = string(e, "command", (1, 1000), true)?.unwrap_or_default();
        let args = match e.get("args") {
            None => Vec::new(),
            Some(Value::Array(a)) if a.len() <= 100 && a.iter().all(Value::is_string) => a.clone(),
            _ => return Err(invalid()),
        };
        let env = strings(e, "env")?;
        let command = js::trim(command);
        if command.is_empty() {
            return refuse("invalid_input", "Give the program to run");
        }
        if env.keys().any(|k| k.is_empty() || k.contains('=')) {
            return refuse(
                "invalid_input",
                "The name of an environment variable is not empty and has no \"=\"",
            );
        }
        let stored = json!({ "command": command, "args": args, "env": env });
        if stored.to_string().contains("\\u0000") {
            return Err(invalid());
        }
        return Ok(("stdio", stored));
    }
    only(&["url", "headers"])?;
    let url = js::trim(string(e, "url", (1, 2000), true)?.unwrap_or_default());
    if !url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host()) {
        return refuse(
            "invalid_input",
            "The address starts with http:// or https://",
        );
    }
    let headers = strings(e, "headers")?;
    let fits = |(name, value): (&String, &Value)| {
        HeaderName::from_bytes(name.as_bytes()).is_ok()
            && HeaderValue::from_str(value.as_str().unwrap_or_default()).is_ok()
    };
    if !headers.iter().all(fits) {
        return refuse(
            "invalid_input",
            "A header name or value has characters it cannot have",
        );
    }
    Ok(("http", json!({ "url": url, "headers": headers })))
}

// ── storage ──────────────────────────────────────────────────────────────

async fn seal(sp: &Sp<'_>, user: &str, ws: &str, value: &Value) -> Out<VaultCiphertext> {
    let native = sp
        .state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let row = VaultKeyRow {
        scope: "space",
        user_id: user,
        workspace_id: Some(ws),
    };
    let sealed = native
        .vault_keys()
        .await?
        .encrypt_for_row(row, &value.to_string())
        .map_err(|e| Failure::internal(e.to_string()))?;
    Ok(sealed)
}

async fn forget_endpoint(c: &mut PgConnection, ws: &str, id: &str) -> Out<()> {
    sqlx::query(
        "DELETE FROM vault WHERE scope = 'space' AND workspace_id = $1::uuid AND name = $2",
    )
    .bind(ws)
    .bind(space_bridge::secret_name(id))
    .execute(c)
    .await?;
    Ok(())
}

async fn store_endpoint(
    c: &mut PgConnection,
    user: &str,
    ws: &str,
    id: &str,
    sealed: &VaultCiphertext,
) -> Out<()> {
    forget_endpoint(&mut *c, ws, id).await?;
    sqlx::query(
        "INSERT INTO vault (scope, user_id, workspace_id, name, credential_type, encrypted_value,
           encryption_iv, encryption_auth_tag, key_version, tags)
         VALUES ('space', $1, $2::uuid, $3, 'other', $4, $5, $6, $7, ARRAY['space-secret'])",
    )
    .bind(user)
    .bind(ws)
    .bind(space_bridge::secret_name(id))
    .bind(&sealed.encrypted_value)
    .bind(&sealed.encryption_iv)
    .bind(&sealed.encryption_auth_tag)
    .bind(sealed.key_version)
    .execute(c)
    .await?;
    Ok(())
}

/// The space's activity: what was done to which connection.
async fn note(
    c: &mut PgConnection,
    user: &str,
    ws: &str,
    (id, name): (&str, &str),
    done: &str,
    tool: Option<&str>,
) -> Out<()> {
    let mut details = json!({ "connection": name, "change": done });
    if let Some(tool) = tool {
        details["tool"] = json!(tool);
    }
    audit(
        c,
        user,
        "space_updated",
        ws,
        Some(("space_connection", id)),
        details,
    )
    .await
}

/// `released`: the names and modes of its tools.
fn json_of(row: &Row, released: &[Release]) -> Value {
    let named = |mode: Mode| -> Vec<&str> {
        let of = released.iter().filter(|r| r.is(mode));
        of.map(|r| r.name.as_str()).collect()
    };
    json!({
        "id": row.id,
        "name": row.name,
        "transport": row.transport,
        "protectionLevel": row.protection_level,
        "callTimeoutSeconds": row.call_timeout_seconds,
        "changeTtlHours": row.change_ttl_hours,
        "state": row.state,
        "tools": named(Mode::Read),
        "proposeTools": named(Mode::Propose),
    })
}

async fn answer(sp: &Sp<'_>, ws: &str, id: &str) -> Out<Reply> {
    let row = find(sp, ws, id).await?;
    let tools = space_bridge::releases(sp.db, &row.id).await?;
    Ok(Reply::ok(json_of(&row, &tools)))
}

// ── routes ───────────────────────────────────────────────────────────────

/// `GET /api/spaces/{id}/connections`: every member but a guest, who gets none.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let user = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let m = require_member(&sp, &user, &id, "read").await?;
            if m.role == "guest" || m.scope.is_some() {
                return Ok(Reply::ok(json!({ "connections": [], "canSetUp": false })));
            }
            let mut connections = Vec::new();
            for row in space_bridge::rows(sp.db, &id).await? {
                let tools = space_bridge::releases(sp.db, &row.id).await?;
                connections.push(json_of(&row, &tools));
            }
            Ok(Reply::ok(json!({
                "connections": connections,
                "canSetUp": m.role == "owner" && p.is_admin(),
            })))
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/connections`: all its tools start blocked.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(
                &bytes,
                &["name", "protectionLevel", "callTimeoutSeconds", "endpoint"],
            )?;
            let name = name(&b, true)?.ok_or_else(invalid)?;
            let level = level(&b)?.ok_or_else(invalid)?;
            let timeout = timeout(&b)?.unwrap_or(60);
            let (transport, endpoint) = endpoint(&b)?;
            let sp = Sp::new(&state).await?;
            let user = installer(&sp, &p, &headers, &id).await?;
            let sealed = seal(&sp, &user, &id, &endpoint).await?;
            let mut tx = sp.db.begin().await?;
            // Two at once are counted one after the other.
            sqlx::query("SELECT 1 FROM workspaces WHERE id = $1::uuid FOR NO KEY UPDATE")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM space_connections WHERE workspace_id = $1::uuid",
            )
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
            if count >= MAX_CONNECTIONS {
                return refuse(
                    "too_many",
                    format!("A space can have {MAX_CONNECTIONS} connections"),
                );
            }
            let connection: String = sqlx::query_scalar(
                "INSERT INTO space_connections (workspace_id, name, transport, protection_level,
                   call_timeout_seconds, set_up_by)
                 VALUES ($1::uuid, $2, $3, $4::int2, $5, $6::uuid) RETURNING id::text",
            )
            .bind(&id)
            .bind(&name)
            .bind(transport)
            .bind(level)
            .bind(timeout)
            .bind(&user)
            .fetch_one(&mut *tx)
            .await?;
            store_endpoint(&mut tx, &user, &id, &connection, &sealed).await?;
            note(&mut tx, &user, &id, (&connection, &name), "added", None).await?;
            tx.commit().await?;
            answer(&sp, &id, &connection).await
        }
        .await,
    )
}

/// `PUT /api/spaces/{id}/connections/{connectionId}/endpoint`: another
/// program, address or login. Whoever sets it answers for it from now on.
pub(crate) async fn set_endpoint(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, connection)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["endpoint"])?;
            let (transport, endpoint) = endpoint(&b)?;
            let sp = Sp::new(&state).await?;
            let user = installer(&sp, &p, &headers, &id).await?;
            let row = find(&sp, &id, &connection).await?;
            let sealed = seal(&sp, &user, &id, &endpoint).await?;
            let mut tx = sp.db.begin().await?;
            // First the row: it is locked for a second person who does the same.
            sqlx::query(
                "UPDATE space_connections SET transport = $2, set_up_by = $3::uuid,
                   revision = revision + 1, endpoint_revision = endpoint_revision + 1,
                   updated_at = now() WHERE id = $1::uuid",
            )
            .bind(&row.id)
            .bind(transport)
            .bind(&user)
            .execute(&mut *tx)
            .await?;
            store_endpoint(&mut tx, &user, &id, &row.id, &sealed).await?;
            let why = format!("The connection \"{}\" was set up again.", row.name);
            stop_open(&mut tx, "connection_id", &row.id, &why).await?;
            note(
                &mut tx,
                &user,
                &id,
                (&row.id, &row.name),
                "set up again",
                None,
            )
            .await?;
            tx.commit().await?;
            space_bridge::close(&row.id).await;
            answer(&sp, &id, &row.id).await
        }
        .await,
    )
}

/// `PATCH /api/spaces/{id}/connections/{connectionId}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, connection)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(
                &bytes,
                &[
                    "name",
                    "protectionLevel",
                    "callTimeoutSeconds",
                    "changeTtlHours",
                    "paused",
                ],
            )?;
            let (name, level) = (name(&b, false)?, level(&b)?);
            let (timeout, paused) = (timeout(&b)?, boolean(&b, "paused")?);
            let ttl = change_ttl(&b)?;
            let sp = Sp::new(&state).await?;
            let user = owner(&sp, &p, &headers, &id).await?;
            let row = find(&sp, &id, &connection).await?;
            let mut tx = sp.db.begin().await?;
            // The timeout is a property of the open connection.
            sqlx::query(
                "UPDATE space_connections SET
                   name = coalesce($2, name),
                   protection_level = coalesce($3::int2, protection_level),
                   revision = revision
                     + CASE WHEN coalesce($4, call_timeout_seconds) <> call_timeout_seconds THEN 1 ELSE 0 END,
                   call_timeout_seconds = coalesce($4, call_timeout_seconds),
                   paused_at = CASE WHEN $5 IS NULL THEN paused_at WHEN $5 THEN coalesce(paused_at, now()) END,
                   change_ttl_hours = coalesce($6, change_ttl_hours),
                   updated_at = now()
                 WHERE id = $1::uuid",
            )
            .bind(&row.id)
            .bind(&name)
            .bind(level)
            .bind(timeout)
            .bind(paused)
            .bind(ttl)
            .execute(&mut *tx)
            .await?;
            let change = match paused {
                Some(true) => "paused",
                Some(false) => "resumed",
                None => "edited",
            };
            let named = name.as_deref().unwrap_or(&row.name);
            note(&mut tx, &user, &id, (&row.id, named), change, None).await?;
            tx.commit().await?;
            if paused == Some(true) {
                space_bridge::close(&row.id).await;
            } else {
                // What was approved while it was paused.
                runner::kick(&state, &row.id);
            }
            answer(&sp, &id, &row.id).await
        }
        .await,
    )
}

/// `DELETE /api/spaces/{id}/connections/{connectionId}`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, connection)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    done(
        async {
            let sp = Sp::new(&state).await?;
            let user = owner(&sp, &p, &headers, &id).await?;
            let row = find(&sp, &id, &connection).await?;
            let mut tx = sp.db.begin().await?;
            sqlx::query("DELETE FROM space_connections WHERE id = $1::uuid")
                .bind(&row.id)
                .execute(&mut *tx)
                .await?;
            forget_endpoint(&mut tx, &id, &row.id).await?;
            let why = format!("The connection \"{}\" was removed.", row.name);
            stop_open(&mut tx, "connection_id", &row.id, &why).await?;
            note(&mut tx, &user, &id, (&row.id, &row.name), "removed", None).await?;
            tx.commit().await?;
            space_bridge::close(&row.id).await;
            Ok(Reply::ok(json!({ "removed": true })))
        }
        .await,
    )
}

/// The server cannot be used now. Who may set the address reads what kind of
/// trouble it is, with the host at most.
fn unavailable<T>(p: &Principal, trouble: Trouble) -> Out<T> {
    let mut message = trouble.message;
    if let Some(detail) = trouble.detail.filter(|_| p.is_admin()) {
        message = format!("{message} {detail}");
    }
    refuse("connection_unavailable", message)
}

fn stored(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or(Value::Null)
}

fn check_json(release: &Release) -> Option<Value> {
    let tool = release.check_tool.as_ref()?;
    let arguments = stored(release.check_arguments.as_ref()?);
    Some(json!({ "tool": tool, "arguments": arguments }))
}

/// The entry check of a tool that is released for proposing: a tool that is
/// released for reading, and for each of its arguments the argument of `tool`
/// that has the value.
fn entry_check(
    b: &Map<String, Value>,
    released: &[Release],
    tool: &Offered,
) -> Out<Option<(String, Value)>> {
    let check = match b.get("check") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(check)) => check,
        Some(_) => return Err(invalid()),
    };
    let name = string(check, "tool", (1, 1000), true)?.unwrap_or_default();
    let arguments = strings(check, "arguments")?;
    let Some(reader) = released.iter().find(|r| r.name == name && r.is(Mode::Read)) else {
        return refuse(
            "invalid_input",
            "The tool that checks the entry has to be released for reading first",
        );
    };
    let takes = |definition: &Value, argument: &str| {
        definition["inputSchema"]["properties"]
            .get(argument)
            .is_some()
    };
    let reads = stored(&reader.definition);
    let fits = !arguments.is_empty()
        && check.keys().all(|k| k == "tool" || k == "arguments")
        && arguments.iter().all(|(to, from)| {
            takes(&reads, to) && takes(&tool.definition, from.as_str().unwrap_or_default())
        });
    if !fits {
        return refuse(
            "invalid_input",
            "Choose, for the arguments of the check, arguments that the changing tool has",
        );
    }
    Ok(Some((name.to_owned(), Value::Object(arguments))))
}

/// `GET /api/spaces/{id}/connections/{connectionId}/tools`: what the server
/// offers now, next to what is released. Connects.
pub(crate) async fn tools(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, connection)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let user = actor(&p)?;
            let sp = Sp::new(&state).await?;
            require_member(&sp, &user, &id, "manage_space").await?;
            let row = find(&sp, &id, &connection).await?;
            let offered = match space_bridge::offered(&state, &row.id).await {
                Ok(offered) => offered,
                Err(trouble) => return unavailable(&p, trouble),
            };
            let released = space_bridge::releases(sp.db, &row.id).await?;
            let mut tools: Vec<Value> = offered
                .iter()
                .map(|tool| {
                    let release = released.iter().find(|r| r.name == tool.name);
                    let (state, before) = match release {
                        None => ("blocked", Value::Null),
                        Some(r) if r.hash == tool.hash => (r.mode.as_str(), Value::Null),
                        Some(r) => ("changed", js::shown(&stored(&r.definition))),
                    };
                    json!({
                        "name": tool.name, "state": state, "hash": tool.hash,
                        "definition": js::shown(&tool.definition), "releasedDefinition": before,
                        "releasedMode": release.map(|r| &r.mode), "check": release.and_then(check_json),
                    })
                })
                .collect();
            for release in &released {
                if !offered.iter().any(|tool| tool.name == release.name) {
                    tools.push(json!({
                        "name": release.name, "state": "gone", "hash": null, "definition": null,
                        "releasedDefinition": js::shown(&stored(&release.definition)),
                        "releasedMode": release.mode, "check": check_json(release),
                    }));
                }
            }
            Ok(Reply::ok(json!({ "tools": tools })))
        }
        .await,
    )
}

/// `PUT /api/spaces/{id}/connections/{connectionId}/tools`: release a tool for
/// reading or for proposing changes (with a check of the entry), or block it.
/// The release holds for what the owner saw (`hash`).
pub(crate) async fn release(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, connection)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["name", "mode", "hash", "check"])?;
            let tool = string(&b, "name", (1, 1000), true)?.unwrap_or_default();
            let mode = literal(&b, "mode", &["read", "propose", "blocked"], true)?.unwrap_or_default();
            let hash = string(&b, "hash", (64, 64), mode != "blocked")?;
            if mode != "propose" && b.contains_key("check") {
                return Err(invalid());
            }
            let sp = Sp::new(&state).await?;
            let user = owner(&sp, &p, &headers, &id).await?;
            let row = find(&sp, &id, &connection).await?;
            let named = (row.id.as_str(), row.name.as_str());
            if mode == "blocked" {
                let mut tx = sp.db.begin().await?;
                let blocked = sqlx::query(
                    "DELETE FROM space_connection_tools WHERE connection_id = $1::uuid AND name = $2",
                )
                .bind(&row.id)
                .bind(tool)
                .execute(&mut *tx)
                .await?;
                if blocked.rows_affected() > 0 {
                    note(&mut tx, &user, &id, named, "blocked", Some(tool)).await?;
                }
                tx.commit().await?;
                return answer(&sp, &id, &row.id).await;
            }
            let offered = match space_bridge::offered(&state, &row.id).await {
                Ok(offered) => offered,
                Err(trouble) => return unavailable(&p, trouble),
            };
            let Some(now) = offered.iter().find(|t| t.name == tool) else {
                return refuse("not_found", "The server does not offer this tool");
            };
            if hash != Some(now.hash.as_str()) {
                return refuse(
                    "tool_changed",
                    "The server has changed this tool since you opened it. Look at it again.",
                );
            }
            let definition = now.definition.to_string();
            if definition.len() > MAX_DEFINITION_BYTES || definition.contains("\\u0000") {
                return refuse(
                    "invalid_input",
                    "The description of this tool is too long or not readable, so it stays blocked",
                );
            }
            let released = space_bridge::releases(sp.db, &row.id).await?;
            let (check, check_arguments) = entry_check(&b, &released, now)?.unzip();
            let mut tx = sp.db.begin().await?;
            sqlx::query(
                "INSERT INTO space_connection_tools (connection_id, workspace_id, name, hash, definition, released_by,
                   mode, check_tool, check_arguments)
                 VALUES ($1::uuid, $2::uuid, $3, $4, $5::jsonb, $6::uuid, $7, $8, $9::jsonb)
                 ON CONFLICT (connection_id, name) DO UPDATE SET hash = excluded.hash,
                   definition = excluded.definition, released_by = excluded.released_by, released_at = now(),
                   mode = excluded.mode, check_tool = excluded.check_tool, check_arguments = excluded.check_arguments",
            )
            .bind(&row.id)
            .bind(&id)
            .bind(tool)
            .bind(&now.hash)
            .bind(&definition)
            .bind(&user)
            .bind(mode)
            .bind(check)
            .bind(check_arguments.map(|a| a.to_string()))
            .execute(&mut *tx)
            .await?;
            let what = if mode == "read" {
                "released"
            } else {
                "released for proposing"
            };
            note(&mut tx, &user, &id, named, what, Some(tool)).await?;
            tx.commit().await?;
            answer(&sp, &id, &row.id).await
        }
        .await,
    )
}

#[cfg(test)]
#[path = "space_connections_pg_tests.rs"]
mod pg_tests;
