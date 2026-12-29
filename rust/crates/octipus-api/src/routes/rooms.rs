//! Rooms and space memory: the `rooms`-tagged routes of
//! src/api/routes/rooms.ts over src/core/rooms/{access,service,listen,
//! events,presence,membership,notifications}.ts and src/core/spaces/memory.ts.
//!
//! Every post is stored here and fanned out through the Rust gateway
//! (`room.message`) and the `notifications` table, as Node's `fanOutMessage`
//! does. An addressed post (the toggle, `@octipus`, a view answer) is queued
//! for the room's agent and room commands act on that queue ([`queue`]).

// Ports of Node functions keep their shape (long handlers, row tuples) and
// JS's exact `===` number compares.
#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    clippy::items_after_statements,
    clippy::needless_pass_by_value,
    clippy::single_match_else,
    clippy::similar_names,
    clippy::unnested_or_patterns,
    clippy::cast_precision_loss,
    clippy::float_cmp
)]

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_models::js;
use octipus_security::crypto::js_trim;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use super::spaces::{
    Out, Read, Refusal, Sp, actor, audit, boolean, can, done, guests_in_rooms, is_archived, iso,
    literal, members_visible_to_guest, membership, membership_of, object, refuse, require_can,
    string, user_labels,
};
use crate::AppState;
use crate::gateway::{BoxFut, ConnectionContext, Gateway, MessageHandler};
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

#[path = "rooms_queue.rs"]
mod queue;
#[cfg(test)]
pub(crate) use queue::{asked_in, hold};

/// The title of the room every new space starts with.
pub(crate) const DEFAULT_ROOM_TITLE: &str = "General";

const REMOVED: &str = "You no longer have access to this room.";

// ── rooms and access (access.ts) ─────────────────────────────────────────

/// `Room`.
#[derive(Clone, Debug)]
pub(crate) struct Room {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    title: String,
    visibility: String,
    created_by: String,
    created_at: String,
    updated_at: String,
}

impl Room {
    fn view(&self, unread: i64, muted: bool) -> Value {
        json!({
            "id": self.id,
            "workspaceId": self.workspace_id,
            "title": self.title,
            "visibility": self.visibility,
            "createdBy": self.created_by,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "unreadCount": unread,
            "muted": muted,
        })
    }
}

type RoomRow = (String, String, String, String, String, String, String);

fn room_cols(alias: &str) -> String {
    format!(
        "{a}.id::text, {a}.workspace_id::text, COALESCE({a}.title, ''), {a}.room_visibility, {a}.user_id::text, {}, {}",
        iso(&format!("{alias}.created_at")),
        iso(&format!("{alias}.updated_at")),
        a = alias
    )
}

fn room_of(r: RoomRow) -> Room {
    Room {
        id: r.0,
        workspace_id: r.1,
        title: r.2,
        visibility: r.3,
        created_by: r.4,
        created_at: r.5,
        updated_at: r.6,
    }
}

/// `loadRoom`.
async fn load_room(c: &mut PgConnection, room_id: &str) -> Out<Option<Room>> {
    if !is_uuid(room_id) {
        return Ok(None);
    }
    let row: Option<RoomRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {} FROM sessions s WHERE s.id = $1::uuid AND s.kind = 'room'
           AND s.workspace_id IS NOT NULL AND s.room_visibility IS NOT NULL LIMIT 1",
        room_cols("s")
    )))
    .bind(room_id)
    .fetch_optional(&mut *c)
    .await?;
    Ok(row.map(room_of))
}

/// `RoomAccess`.
pub(crate) struct Access {
    role: String,
    room: Room,
}

/// `accessToRoom`.
async fn access_to_room(
    c: &mut PgConnection,
    hosts: bool,
    user: &str,
    room: &Room,
) -> Out<Option<Access>> {
    let Some(m) = membership(c, hosts, user, &room.workspace_id, Read::default()).await? else {
        return Ok(None);
    };
    if let Some(scope) = &m.scope {
        if !scope.rooms.contains(&room.id) {
            return Ok(None);
        }
    } else if room.visibility == "private" {
        let inside: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM room_members WHERE session_id = $1::uuid AND user_id = $2::uuid LIMIT 1",
        )
        .bind(&room.id)
        .bind(user)
        .fetch_optional(&mut *c)
        .await?;
        if inside.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(Access {
        role: m.role,
        room: room.clone(),
    }))
}

/// `roomAccess`.
async fn room_access(
    c: &mut PgConnection,
    hosts: bool,
    user: &str,
    room_id: &str,
) -> Out<Option<Access>> {
    if !is_uuid(user) {
        return Ok(None);
    }
    match load_room(c, room_id).await? {
        Some(room) => access_to_room(c, hosts, user, &room).await,
        None => Ok(None),
    }
}

/// The space of a room `user` may see (`roomAccess(user, room)?.room.workspaceId`).
pub(crate) async fn room_workspace_for(
    state: &AppState,
    user: &str,
    room_id: &str,
) -> Out<Option<String>> {
    if !is_uuid(room_id) {
        return Ok(None);
    }
    let sp = Sp::new(state).await?;
    let mut c = sp.db.acquire().await?;
    Ok(room_access(&mut c, sp.hosts(), user, room_id)
        .await?
        .map(|a| a.room.workspace_id))
}

/// Whether `user` may still ask the agent in the room (`roomAccess` and
/// `can(role, 'run_agent')`), for the listen gate (`authorMayAsk`).
pub(crate) async fn may_ask_agent(state: &AppState, user: &str, room_id: &str) -> Out<bool> {
    let sp = Sp::new(state).await?;
    let mut c = sp.db.acquire().await?;
    Ok(room_access(&mut c, sp.hosts(), user, room_id)
        .await?
        .is_some_and(|a| can(Some(&a.role), "run_agent")))
}

/// `handleRoomListen`: a proactive room's positive probe queues the turn
/// that answers `question` as the member who asked it. `None`: the member
/// may no longer ask here, or the question is not theirs in this room.
pub(crate) async fn listen_turn(
    state: &Arc<AppState>,
    room_id: &str,
    requester: &str,
    question: &str,
) -> Out<Option<usize>> {
    let sp = Sp::new(state).await?;
    let mut c = sp.db.acquire().await?;
    match room_access(&mut c, sp.hosts(), requester, room_id).await? {
        Some(a) if can(Some(&a.role), "run_agent") => {}
        _ => return Ok(None),
    }
    let posted: Option<bool> = sqlx::query_scalar(
        "SELECT role = 'user' AND author_user_id::text = $3 FROM messages WHERE id::text = $1 AND session_id::text = $2",
    )
    .bind(question)
    .bind(room_id)
    .bind(requester)
    .fetch_optional(&mut *c)
    .await?;
    if posted != Some(true) {
        return Ok(None);
    }
    let name = super::spaces::display_names(&mut c, &[requester.to_owned()])
        .await?
        .into_iter()
        .next()
        .map_or_else(|| "A member".to_owned(), |(_, n)| n);
    let req = queue::Request {
        requester_id: requester.to_owned(),
        requester_name: name,
        message_id: question.to_owned(),
        enqueued_at: chrono::Utc::now(),
        again: false,
        asked: crate::turn_tools::Asked::PickedUp,
    };
    Ok(queue::enqueue(state, room_id, req).ok())
}

/// `requireRoom`: `not_found` for a stranger, a missing room and a room of
/// another space alike.
async fn require_room(sp: &Sp<'_>, user: &str, ws: &str, room_id: &str) -> Out<Access> {
    let mut c = sp.db.acquire().await?;
    match room_access(&mut c, sp.hosts(), user, room_id).await? {
        Some(a) if a.room.workspace_id == ws => Ok(a),
        _ => refuse("not_found", "Room not found"),
    }
}

/// `mayManage`.
fn may_manage(a: &Access, user: &str) -> bool {
    a.role == "owner" || (a.room.created_by == user && can(Some(&a.role), "write"))
}

fn require_manage(a: &Access, user: &str) -> Out<()> {
    if may_manage(a, user) {
        Ok(())
    } else {
        refuse(
            "forbidden_role",
            "Only the room's creator or a space owner can change this room",
        )
    }
}

async fn assert_space_open(sp: &Sp<'_>, ws: &str) -> Out<()> {
    let mut c = sp.db.acquire().await?;
    if is_archived(&mut c, ws).await? {
        return refuse("archived", "This space is archived");
    }
    Ok(())
}

/// `assertSpaceMembers`.
async fn assert_space_members(c: &mut PgConnection, ws: &str, ids: &[String]) -> Out<()> {
    let ids = dedupe(ids.iter().cloned());
    if ids.is_empty() {
        return Ok(());
    }
    if !ids.iter().all(|i| is_uuid(i)) {
        return refuse("invalid_input", "Room members must be members of the space");
    }
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT role FROM workspace_members WHERE workspace_id = $1::uuid AND user_id::text = ANY($2)",
    )
    .bind(ws)
    .bind(&ids)
    .fetch_all(&mut *c)
    .await?;
    if roles.len() != ids.len() {
        return refuse("invalid_input", "Room members must be members of the space");
    }
    if roles.iter().any(|r| r == "guest") {
        return refuse(
            "invalid_input",
            "A guest enters the rooms of their scope; change it in the space's member settings",
        );
    }
    Ok(())
}

fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for i in items {
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

/// `createRoomInTx`: the room id.
pub(crate) async fn create_room_in_tx(
    c: &mut PgConnection,
    ws: &str,
    created_by: &str,
    title: &str,
    visibility: &str,
    member_ids: &[String],
) -> Out<String> {
    let id: String = sqlx::query_scalar(
        "INSERT INTO sessions (id, user_id, workspace_id, kind, room_visibility, channel_type, channel_id, title, status, pinned)
         SELECT g.id, $1::uuid, $2::uuid, 'room', $3, 'room', g.id::text, $4, 'active', true
         FROM (SELECT gen_random_uuid() AS id) g RETURNING id::text",
    )
    .bind(created_by)
    .bind(ws)
    .bind(visibility)
    .bind(title)
    .fetch_one(&mut *c)
    .await?;
    if visibility == "private" {
        let ids = dedupe(std::iter::once(created_by.to_owned()).chain(member_ids.iter().cloned()));
        sqlx::query(
            "INSERT INTO room_members (session_id, user_id, added_by)
             SELECT $1::uuid, u::uuid, $2::uuid FROM unnest($3::text[]) u ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(created_by)
        .bind(&ids)
        .execute(&mut *c)
        .await?;
    }
    Ok(id)
}

// ── handlers (rooms.ts) ──────────────────────────────────────────────────

/// `GET /api/spaces/{id}/rooms`: `listRooms`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let m = require_can(membership_of(&sp, &actor, &id).await?, "read")?;
            let scope = m.scope.map(|s| s.rooms);
            let rows: Vec<(RoomRow, Option<bool>, i32)> = {
                let raw: Vec<(String, String, String, String, String, String, String, Option<bool>, i32)> =
                    sqlx::query_as(AssertSqlSafe(format!(
                        "SELECT {}, rr.muted,
                           (SELECT count(*)::int FROM messages m
                             WHERE m.session_id = s.id AND m.role IN ('user','assistant')
                               AND m.author_user_id IS DISTINCT FROM $2::uuid
                               AND (m.metadata->>'kind') IS DISTINCT FROM 'progress'
                               AND (rr.last_read_message_id IS NULL OR (m.created_at, m.id) >
                                 (SELECT r.created_at, r.id FROM messages r WHERE r.id = rr.last_read_message_id)))
                         FROM sessions s
                         LEFT JOIN room_reads rr ON rr.session_id = s.id AND rr.user_id = $2::uuid
                         WHERE s.workspace_id = $1::uuid AND s.kind = 'room'
                           AND CASE WHEN $3::text[] IS NOT NULL THEN s.id::text = ANY($3)
                             ELSE s.room_visibility = 'space' OR EXISTS
                               (SELECT 1 FROM room_members rm WHERE rm.session_id = s.id AND rm.user_id = $2::uuid) END
                         ORDER BY s.created_at, s.id",
                        room_cols("s")
                    )))
                    .bind(&id)
                    .bind(&actor)
                    .bind(scope.as_ref())
                    .fetch_all(sp.db)
                    .await?;
                raw.into_iter()
                    .map(|r| ((r.0, r.1, r.2, r.3, r.4, r.5, r.6), r.7, r.8))
                    .collect()
            };
            let rooms: Vec<Value> = rows
                .into_iter()
                .map(|(row, muted, unread)| {
                    room_of(row).view(i64::from(unread), muted.unwrap_or(false))
                })
                .collect();
            Ok(Reply::ok(json!({ "rooms": rooms })))
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/rooms`: `createRoom`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["title", "visibility", "memberIds"])?;
            let title = string(&b, "title", (1, 120), true)?.unwrap_or_default();
            let visibility = literal(&b, "visibility", &["space", "private"], true)?
                .unwrap_or_default()
                .to_owned();
            let member_ids: Vec<String> = match b.get("memberIds") {
                None => vec![],
                Some(Value::Array(a)) if a.len() <= 200 && a.iter().all(Value::is_string) => a
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                Some(_) => return Err(Refusal::Fail(Failure::Validation("body".into()))),
            };
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let title =
                super::spaces::checked_name(title, "A room title must be 1–120 characters")?
                    .to_owned();
            if visibility == "space" && !member_ids.is_empty() {
                return refuse("invalid_input", "Members are listed for private rooms only");
            }
            assert_space_open(&sp, &id).await?;
            let mut tx = sp.db.begin().await?;
            let read = Read {
                lock: Some("SHARE"),
                any_account: false,
            };
            require_can(
                membership(&mut tx, sp.hosts(), &actor, &id, read).await?,
                "write",
            )?;
            assert_space_members(&mut tx, &id, &member_ids).await?;
            let room_id =
                create_room_in_tx(&mut tx, &id, &actor, &title, &visibility, &member_ids).await?;
            let mut details = json!({ "created": true, "title": title, "visibility": visibility });
            if visibility == "private" {
                details["members"] =
                    json!(dedupe(std::iter::once(actor.clone()).chain(member_ids)));
            }
            audit(
                &mut tx,
                &actor,
                "space_content_changed",
                &id,
                Some(("room", &room_id)),
                details,
            )
            .await?;
            let room = load_room(&mut tx, &room_id)
                .await?
                .ok_or_else(|| Failure::internal("room vanished after creation"))?;
            tx.commit().await?;
            Ok(Reply::status(StatusCode::CREATED, room.view(0, false)))
        }
        .await,
    )
}

/// `GET /api/spaces/{id}/rooms/{roomId}/messages`: `listRoomMessages`.
pub(crate) async fn messages(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    done(
        async {
            let params: Vec<(String, String)> =
                serde_urlencoded::from_str(query.as_deref().unwrap_or("")).unwrap_or_default();
            let get = |k: &str| {
                params
                    .iter()
                    .rev()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.clone())
            };
            let limit = match get("limit") {
                None => None,
                Some(l) if (1..=3).contains(&l.len()) && l.bytes().all(|b| b.is_ascii_digit()) => {
                    l.parse::<i64>().ok()
                }
                Some(_) => return Err(Refusal::Fail(Failure::Validation("query".into()))),
            };
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            require_room(&sp, &actor, &id, &room_id).await?;
            let mut c = sp.db.acquire().await?;
            let page = read_room_messages(
                &mut c,
                &room_id,
                get("before").filter(|s| !s.is_empty()),
                get("after").filter(|s| !s.is_empty()),
                limit,
            )
            .await?;
            Ok(Reply::ok(page))
        }
        .await,
    )
}

type MessageRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<super::spaces::Jsonb>,
);

fn message_cols() -> String {
    format!(
        "m.id::text, m.session_id::text, m.role::text, m.content, m.author_user_id::text, m.agent_id, {}, m.metadata::text",
        iso("m.created_at")
    )
}

/// `readRoomMessages`.
async fn read_room_messages(
    c: &mut PgConnection,
    room_id: &str,
    before: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
) -> Out<Value> {
    let limit = limit.unwrap_or(50).clamp(1, 200);
    let cursor = after.clone().or(before);
    if cursor.as_deref().is_some_and(|c| !is_uuid(c)) {
        return refuse("invalid_input", "Unknown message cursor");
    }
    let cursor_sql = "(SELECT c.created_at, c.id FROM messages c WHERE c.id = $2::uuid AND c.session_id = $1::uuid)";
    let (cmp, order) = match (&cursor, &after) {
        (Some(_), Some(_)) => (format!("AND (m.created_at, m.id) > {cursor_sql}"), "ASC"),
        (Some(_), None) => (format!("AND (m.created_at, m.id) < {cursor_sql}"), "DESC"),
        _ => ("AND ($2::uuid IS NULL OR true)".to_owned(), "DESC"),
    };
    let mut rows: Vec<MessageRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {} FROM messages m
         WHERE m.session_id = $1::uuid AND m.role IN ('user','assistant') {cmp}
         ORDER BY m.created_at {order}, m.id {order} LIMIT $3",
        message_cols()
    )))
    .bind(room_id)
    .bind(cursor.as_deref())
    .bind(limit + 1)
    .fetch_all(&mut *c)
    .await?;
    let has_more = i64::try_from(rows.len()).unwrap_or(i64::MAX) > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    if order == "DESC" {
        rows.reverse();
    }
    let messages = views(c, rows).await?;
    Ok(json!({ "messages": messages, "hasMore": has_more }))
}

/// `views`: `messageView` of each row with its author's name
/// (`authorNamesOf`).
async fn views(c: &mut PgConnection, rows: Vec<MessageRow>) -> Out<Vec<Value>> {
    let ids = dedupe(rows.iter().filter_map(|r| r.4.clone()));
    let labels = user_labels(c, &ids).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let agent = row
                .7
                .as_ref()
                .and_then(|m| m.get("agent"))
                .is_some_and(|a| a == &Value::Bool(true));
            let name = row.4.as_ref().and_then(|author| {
                labels
                    .iter()
                    .find(|(id, ..)| id == author)
                    .map(|(_, name, agent_name)| match agent_name {
                        Some(a) if agent => a.clone(),
                        _ => name.clone(),
                    })
            });
            message_view(row, name)
        })
        .collect())
}

/// `messageView`: only the metadata clients read.
fn message_view(row: MessageRow, author_name: Option<String>) -> Value {
    let (id, room_id, role, content, author, agent_id, created_at, metadata) = row;
    let meta = metadata.map_or(Value::Null, |m| m.0);
    let mut out = Map::new();
    if let Some(c) = meta.get("companion").filter(|c| {
        ["ownerUserId", "ownerName", "name"]
            .iter()
            .all(|k| c.get(k).is_some_and(Value::is_string))
    }) {
        let mut companion = json!({ "ownerUserId": c["ownerUserId"], "ownerName": c["ownerName"], "name": c["name"] });
        if let Some(a) = c.get("appearance").filter(|a| {
            a.get("form")
                .and_then(Value::as_str)
                .is_some_and(|f| ["pebble", "ribbon", "ink"].contains(&f))
                && a.get("color").and_then(Value::as_str).is_some_and(|c| {
                    ["sea-glass", "coral", "lavender", "sunshine", "blue"].contains(&c)
                })
        }) {
            companion["appearance"] = json!({ "form": a["form"], "color": a["color"] });
        }
        out.insert("companion".into(), companion);
    }
    if meta.get("kind").and_then(Value::as_str) == Some("progress") {
        out.insert("kind".into(), json!("progress"));
    }
    for key in ["clientId", "replyTo", "requesterId"] {
        if let Some(v) = meta.get(key).filter(|v| v.is_string()) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(v) = meta.get("addressed").filter(|v| v.is_boolean()) {
        out.insert("addressed".into(), v.clone());
    }
    for key in ["unprompted", "agent"] {
        if meta.get(key) == Some(&Value::Bool(true)) {
            out.insert(key.into(), json!(true));
        }
    }
    if let Some(a) = meta.get("inlineUiAction").filter(|a| {
        a.get("blockId").is_some_and(Value::is_string)
            && a.get("name").is_some_and(Value::is_string)
            && a.get("context").is_some_and(Value::is_object)
    }) {
        out.insert(
            "inlineUiAction".into(),
            json!({ "blockId": a["blockId"], "name": a["name"], "context": a["context"] }),
        );
    }
    json!({
        "id": id,
        "roomId": room_id,
        "role": role,
        "content": content,
        "authorUserId": author,
        "authorName": author_name,
        "agentId": agent_id,
        "createdAt": created_at,
        "metadata": out,
    })
}

const HELP: &str = "Room commands:
  /status        what Octipus is doing in this room
  /stop          stop the running answer (yours; editors and owners: anyone's)
  /stop queue    stop it and clear the queue (editors and owners)
  /cancel        cancel your requests still waiting
  /clear         start the room's conversation with Octipus afresh (room creator, space owner)
  /compact       summarize the room's older messages for Octipus (room creator, space owner)
Ask Octipus with the \"Ask Octipus\" toggle or by writing @octipus.";

/// The command name of a `/…` post, lowercased (`runRoomCommand`).
fn command_name(content: &str) -> String {
    let head = js_trim(content).split(js::js_space).next().unwrap_or("");
    head.get(1..).unwrap_or("").to_lowercase()
}

/// `runRoomCommand` for the commands that need no queue.
fn run_room_command(content: &str) -> String {
    let name = command_name(content);
    match name.as_str() {
        "help" => HELP.to_owned(),
        "model" => {
            "Model choice is per member, not per room: pick your model in your settings.".into()
        }
        "voice" => "Voice mode is not available in a room.".into(),
        "learn" => "Learning is personal and not available in a room.".into(),
        "skills" => "Skill choices are per member, not per room.".into(),
        _ => format!("/{name} is not available in a room. Type /help for the room's commands."),
    }
}

/// `POST /api/spaces/{id}/rooms/{roomId}/messages`: a command answered to the
/// poster, or a post, queued for the agent when it asks Octipus
/// (`postAndQueue`).
pub(crate) async fn post(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["content", "addressed", "clientId", "inlineUi"])?;
            let raw = string(&b, "content", (1, 100_000), true)?.unwrap_or_default();
            let addressed = boolean(&b, "addressed")?;
            let client_id = string(&b, "clientId", (1, 64), false)?.map(str::to_owned);
            let inline = b.get("inlineUi").map(inline_ui_action).transpose()?;
            let actor = actor(&p)?;
            let content = js_trim(raw);
            // WS6: a post that asks the agent needs `api:chat`, as on /api/chat.
            let frame = json!({ "type": "room.post", "content": content,
                "addressed": addressed, "inlineUi": b.get("inlineUi") });
            let scopes = p.user.as_ref().map(|u| u.scopes.as_slice()).unwrap_or_default();
            if let Some(error) = crate::gateway::handlers::frame_scope_error(scopes, &frame) {
                return Ok(Reply::status(
                    StatusCode::FORBIDDEN,
                    json!({ "error": error, "code": "missing_scope" }),
                ));
            }
            let sp = Sp::new(&state).await?;
            if content.starts_with('/') {
                require_room(&sp, &actor, &id, &room_id).await?;
                let answer = queue::command(&state, &sp, &room_id, &actor, content).await?;
                return Ok(Reply::ok(json!({ "commandResult": answer })));
            }
            if inline.is_some() && p.user.as_ref().is_some_and(|u| u.actor_user_id.is_some()) {
                return Ok(Reply::status(
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Interactive answers do not answer while acting as another user." }),
                ));
            }
            let access = require_room(&sp, &actor, &id, &room_id).await?;
            let body = post_and_queue(
                &state,
                &sp,
                &access,
                &actor,
                content,
                client_id.as_deref(),
                addressed == Some(true),
                inline.as_ref(),
            )
            .await?;
            Ok(Reply::status(StatusCode::CREATED, body))
        }
        .await,
    )
}

/// `inlineUi` of a post: `{ action: { blockId, name, componentId, context,
/// data? } }`, strict; the action, or 422.
fn inline_ui_action(v: &Value) -> Out<Value> {
    let bad = || Refusal::Fail(Failure::Validation("body".into()));
    let outer = v.as_object().filter(|o| o.len() == 1).ok_or_else(bad)?;
    let a = outer
        .get("action")
        .and_then(Value::as_object)
        .ok_or_else(bad)?;
    let text = |k: &str| {
        a.get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| (1..=64).contains(&js::utf16_len(s)))
    };
    let ok = a
        .keys()
        .all(|k| ["blockId", "name", "componentId", "context", "data"].contains(&k.as_str()))
        && a.get("blockId")
            .and_then(Value::as_str)
            .is_some_and(|s| uuid::Uuid::try_parse(s).is_ok() && s.len() == 36)
        && text("name")
        && text("componentId")
        && a.get("context").is_some_and(Value::is_object)
        && a.get("data").is_none_or(Value::is_object);
    if ok {
        Ok(Value::Object(a.clone()))
    } else {
        Err(bad())
    }
}

/// `postAndQueue` after the access read: the stored post, queued when it
/// asks Octipus. `{ messageId, message, clientId?, queuedPosition? | notQueued? }`.
#[allow(clippy::too_many_arguments)] // `postAndQueue`'s input, flattened
async fn post_and_queue(
    state: &Arc<AppState>,
    sp: &Sp<'_>,
    access: &Access,
    actor: &str,
    content: &str,
    client_id: Option<&str>,
    addressed: bool,
    inline: Option<&Value>,
) -> Out<Value> {
    let (message_id, message, addressed) =
        store_post(sp, access, actor, content, client_id, addressed, inline).await?;
    let mut body = json!({ "messageId": message_id, "message": message });
    if let Some(cid) = client_id {
        body["clientId"] = json!(cid);
    }
    let room = &access.room.id;
    // While a turn runs (steering S11b): the requester's addressed post goes
    // into it; an answer to an interactive block is a request of its own.
    // A bound channel's message with files, or a plain mention in a chat
    // without threads (a new request there), is never steered.
    let bridged_no_steer = BRIDGED
        .try_with(|b| b["hasFiles"] == Value::Bool(true) || b["noSteer"] == Value::Bool(true))
        .unwrap_or(false);
    if addressed
        && inline.is_none()
        && !bridged_no_steer
        && can(Some(&access.role), "run_agent")
        && queue::steer(room, actor, &message_id, content)
    {
        // Its answer, if the turn ends without reading it and it runs again,
        // is relayed to a bound thread like any other.
        sqlx::query(
            "UPDATE messages SET metadata = coalesce(metadata, '{}'::jsonb) || '{\"steered\": true}'::jsonb
             WHERE id = $1::uuid",
        )
        .bind(&message_id)
        .execute(sp.db)
        .await?;
        body["delivery"] = json!("steered");
        return Ok(body);
    }
    if addressed {
        match queue::handle_room_message(state, sp, room, actor, &message_id).await? {
            Ok(position) => body["queuedPosition"] = json!(position),
            Err(why) => body["notQueued"] = json!(why),
        }
    } else if let Some(requester) = queue::running_requester(room)
        && listens_in(sp.db, room).await?
    {
        let mut c = sp.db.acquire().await?;
        let name = super::spaces::display_names(&mut c, &[actor.to_owned()])
            .await?
            .into_iter()
            .next()
            .map_or_else(|| "A member".to_owned(), |(_, n)| n);
        drop(c);
        let note = crate::routes::channels::group_steer::render_note(
            crate::routes::channels::group_steer::Place::Room,
            &name,
            requester == actor,
            content,
            false,
            &crate::routes::channels::group::fence_tag(),
        );
        if queue::note(room, note) {
            body["delivery"] = json!("context");
        }
    }
    Ok(body)
}

/// Whether the room's running turns hear its other posts (S11b; on unless
/// the room's creator or a space owner switched it off).
pub(crate) async fn listens_in(db: &sqlx::PgPool, room: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT listen_in FROM room_modes WHERE session_id = $1::uuid), true)",
    )
    .bind(room)
    .fetch_one(db)
    .await
}

/// The requester of the room's running turn (S11b, for bound channels).
pub(crate) fn running_requester(room: &str) -> Option<String> {
    queue::running_requester(room)
}

/// Context for the room's running turn (S11b, for bound channels).
pub(crate) fn note_running(room: &str, text: String) -> bool {
    queue::note(room, text)
}

tokio::task_local! {
    /// `postRoomMessage`'s `bridged` input: set around [`post`] by the group
    /// bridge for a member's message from the platform, never by a request.
    pub(crate) static BRIDGED: Value;
}

/// `postRoomMessage` after the access read: stored, read position moved,
/// fanned out. `(message id, view, addressed)`.
// ponytail: the member's companion identity on an addressed post and
// `mentionsOwnCompanion` are not read; the view answer is checked for its
// block (kind `view`) but not against the view's actions
// (`validateViewAction`), and its state is not recorded on the block.
async fn store_post(
    sp: &Sp<'_>,
    access: &Access,
    actor: &str,
    content: &str,
    client_id: Option<&str>,
    addressed: bool,
    inline: Option<&Value>,
) -> Out<(String, Value, bool)> {
    if !can(Some(&access.role), "comment") {
        return refuse(
            "forbidden_role",
            format!("Your role ({}) cannot post in this room", access.role),
        );
    }
    assert_space_open(sp, &access.room.workspace_id).await?;
    if content.is_empty() {
        return refuse("invalid_input", "A post needs text");
    }
    let answer = match inline {
        Some(action) => Some(inline_ui_answer(sp, &access.room.id, action).await?),
        None => None,
    };
    let addressed =
        addressed || answer.is_some() || crate::gateway::handlers::mentions_octipus(content);
    let room_id = &access.room.id;
    let mut metadata = Map::new();
    if let Some(cid) = client_id {
        metadata.insert("clientId".into(), json!(cid));
    }
    if let Some(answer) = answer {
        metadata.insert("inlineUiAction".into(), answer);
    }
    if let Ok(bridged) = BRIDGED.try_with(Value::clone) {
        metadata.insert("bridged".into(), bridged);
    }
    metadata.insert("addressed".into(), json!(addressed));
    let mut c = sp.db.acquire().await?;
    let row: MessageRow = sqlx::query_as(AssertSqlSafe(format!(
        "INSERT INTO messages AS m (session_id, role, content, author_user_id, metadata, created_at)
         VALUES ($1::uuid, 'user', $2, $3::uuid, $4::jsonb, now()) RETURNING {}",
        message_cols()
    )))
    .bind(room_id)
    .bind(content)
    .bind(actor)
    .bind(Value::Object(metadata).to_string())
    .fetch_one(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE sessions SET message_count = message_count + 1, token_count = token_count + 0,
           updated_at = now() WHERE id = $1::uuid",
    )
    .bind(room_id)
    .execute(&mut *c)
    .await?;
    set_read_position(&mut c, room_id, actor, &row.0).await?;
    let message_id = row.0.clone();
    let message = views(&mut c, vec![row])
        .await?
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    fan_out(sp, &mut c, &access.room, actor, &message).await;
    Ok((message_id, message, addressed))
}

/// `roomInlineUiAnswer`: the stored block the answer names, or the post's
/// refusal. The record `{ blockId, name, context }`.
async fn inline_ui_answer(sp: &Sp<'_>, room: &str, action: &Value) -> Out<Value> {
    let block = action["blockId"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let row: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT id::text, kind, view IS NOT NULL FROM inline_ui_blocks WHERE id = $1::uuid AND session_id = $2::uuid LIMIT 1",
    )
    .bind(&block)
    .bind(room)
    .fetch_optional(sp.db)
    .await?;
    let refused = |why: String| {
        refuse(
            "invalid_input",
            format!("The interactive answer was not sent: {why}"),
        )
    };
    match row {
        None => refused(format!(
            "there is no interactive answer {} in this conversation",
            action["blockId"].as_str().unwrap_or_default()
        )),
        Some((id, kind, has_view)) if kind != "view" || !has_view => refused(format!(
            "interactive answer {id} has no buttons that answer"
        )),
        Some((id, ..)) => {
            Ok(json!({ "blockId": id, "name": action["name"], "context": action["context"] }))
        }
    }
}

/// `fanOutMessage` + `notifyRoomMessage` of a member's plain post (no
/// mention, no marker): `room.message` to the room's subscribers, a
/// `room_message` notice to each member who may enter and has not muted it.
// ponytail: the push to phones and the live `notification` frame are the
// notification service's (3j-3b-8c); members of other installs are noticed
// through federation (3j-3b-8d).
async fn fan_out(sp: &Sp<'_>, c: &mut PgConnection, room: &Room, author: &str, message: &Value) {
    let mut payload = json!({ "roomId": room.id, "message": message });
    if let Some(cid) = message["metadata"].get("clientId") {
        payload["clientId"] = cid.clone();
    }
    publish_room_event(sp, &room.id, "room.message", payload);
    // `startGroupBridgeRelay`: nothing reaches a chat while channels are off.
    if crate::routes::tool_registry::modules_on(&sp.settings().modules_enabled).contains("channels")
        && let Some(id) = message["id"].as_str()
    {
        super::channels::relay::relay_room_message(sp.db.clone(), room.id.clone(), id.to_owned());
    }
    let notified = async {
        let members: Vec<(String, String, String, bool)> = sqlx::query_as(
            "SELECT u.id::text, u.kind, lower(u.username), coalesce(rr.muted, false)
             FROM workspace_members wm JOIN users u ON u.id = wm.user_id
             LEFT JOIN room_reads rr ON rr.session_id = $2::uuid AND rr.user_id = u.id
             WHERE wm.workspace_id = $1::uuid AND u.is_active",
        )
        .bind(&room.workspace_id)
        .bind(&room.id)
        .fetch_all(&mut *c)
        .await?;
        let author_name = message["authorName"].as_str().unwrap_or("A member");
        let title = format!("{author_name} in {}", room.title);
        let text = message["content"].as_str().unwrap_or_default();
        let body = if js::utf16_len(text) > 280 {
            let cut = js::utf16_to_byte(text, 277);
            format!("{}…", &text[..cut])
        } else {
            text.to_owned()
        };
        let meta =
            json!({ "spaceId": room.workspace_id, "roomId": room.id, "messageId": message["id"] })
                .to_string();
        let (names, handles) = mentions(text);
        for (user, kind, name, muted) in members {
            let remote = kind == "remote";
            if user == author || (remote && !handles.contains(&name)) || (!remote && muted) {
                continue;
            }
            if access_to_room(c, sp.hosts(), &user, room).await?.is_none() {
                continue;
            }
            if remote {
                if let Some(gw) = sp.gateway() {
                    let event = octipus_agent::hub::NewEvent::new(
                        "room.mention",
                        "rooms",
                        Some(&user),
                        Some(&room.id),
                        json!({"roomId":room.id,"spaceId":room.workspace_id,
                            "messageId":message["id"], "roomTitle":room.title, "poster":author_name,
                            "excerpt":body, "createdAt":message["createdAt"]}),
                    );
                    gw.hub().publish_event(event);
                }
                continue;
            }
            notification(c, room, &user, "room_message", &title, &body, &meta).await?;
            if names.contains(&name) {
                let title = format!("{author_name} mentioned you in {}", room.title);
                notification(c, room, &user, "room_mention", &title, &body, &meta).await?;
            }
        }
        Out::Ok(())
    };
    if notified.await.is_err() {
        tracing::error!(room_id = room.id, "Room message notifications failed");
    }
}

async fn notification(
    c: &mut PgConnection,
    room: &Room,
    user: &str,
    kind: &str,
    title: &str,
    body: &str,
    meta: &str,
) -> Out<()> {
    sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(user)
    .bind(&room.workspace_id)
    .bind(kind)
    .bind(title)
    .bind(body)
    .bind(meta)
    .execute(c)
    .await?;
    Ok(())
}

fn mentions(
    content: &str,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    static LOCAL: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^A-Za-z0-9_@])@([A-Za-z0-9][A-Za-z0-9_.-]{0,63})").ok()
    });
    static REMOTE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[^A-Za-z0-9_@])@(~[A-Za-z0-9][A-Za-z0-9_.-]{0,63}@[A-Za-z2-7]{8})")
            .ok()
    });
    let local = LOCAL
        .iter()
        .flat_map(|re| re.captures_iter(content))
        .filter_map(|m| m.get(1))
        .map(|m| m.as_str().trim_end_matches(['.', '-']).to_ascii_lowercase())
        .filter(|name| name != "octipus")
        .collect();
    let remote = REMOTE
        .iter()
        .flat_map(|re| re.captures_iter(content))
        .filter_map(|m| m.get(1))
        .filter(|m| {
            content
                .as_bytes()
                .get(m.end())
                .is_none_or(|b| !b.is_ascii_alphanumeric() && !matches!(*b, b'_' | b'@'))
        })
        .map(|m| m.as_str().to_ascii_lowercase())
        .collect();
    (local, remote)
}

async fn set_read_position(c: &mut PgConnection, room: &str, user: &str, message: &str) -> Out<()> {
    sqlx::query(
        "INSERT INTO room_reads (session_id, user_id, last_read_message_id) VALUES ($1::uuid, $2::uuid, $3::uuid)
         ON CONFLICT (session_id, user_id) DO UPDATE SET last_read_message_id = EXCLUDED.last_read_message_id",
    )
    .bind(room)
    .bind(user)
    .bind(message)
    .execute(&mut *c)
    .await?;
    Ok(())
}

async fn is_muted(sp: &Sp<'_>, room: &str, user: &str) -> Out<bool> {
    let muted: Option<bool> = sqlx::query_scalar(
        "SELECT muted FROM room_reads WHERE session_id = $1::uuid AND user_id = $2::uuid LIMIT 1",
    )
    .bind(room)
    .bind(user)
    .fetch_optional(sp.db)
    .await?;
    Ok(muted.unwrap_or(false))
}

/// `PATCH /api/spaces/{id}/rooms/{roomId}`: `updateRoom`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["title", "visibility"])?;
            let title = string(&b, "title", (1, 120), false)?;
            let visibility = literal(&b, "visibility", &["space", "private"], false)?.map(str::to_owned);
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let access = require_room(&sp, &actor, &id, &room_id).await?;
            require_manage(&access, &actor)?;
            assert_space_open(&sp, &id).await?;
            let title = match title {
                Some(t) => Some(
                    super::spaces::checked_name(t, "A room title must be 1–120 characters")?.to_owned(),
                ),
                None => None,
            };
            let changed = visibility
                .as_ref()
                .is_some_and(|v| *v != access.room.visibility);
            let mut tx = sp.db.begin().await?;
            if changed && visibility.as_deref() == Some("private") {
                sqlx::query("SELECT id FROM sessions WHERE id = $1::uuid FOR UPDATE")
                    .bind(&room_id)
                    .execute(&mut *tx)
                    .await?;
                let bound: Option<i32> = sqlx::query_scalar(
                    "SELECT 1 FROM group_channel_rooms WHERE session_id = $1::uuid LIMIT 1",
                )
                .bind(&room_id)
                .fetch_optional(&mut *tx)
                .await?;
                if bound.is_some() {
                    return refuse(
                        "invalid_input",
                        "This room is bound to a group channel, whose members read it: unbind the channel before making the room private",
                    );
                }
            }
            sqlx::query(
                "UPDATE sessions SET title = COALESCE($2, title), room_visibility = COALESCE($3, room_visibility),
                   updated_at = now() WHERE id = $1::uuid AND kind = 'room'",
            )
            .bind(&room_id)
            .bind(title.as_deref())
            .bind(visibility.as_deref())
            .execute(&mut *tx)
            .await?;
            if changed && visibility.as_deref() == Some("private") {
                let keep = dedupe([access.room.created_by.clone(), actor.clone()]);
                sqlx::query(
                    "INSERT INTO room_members (session_id, user_id, added_by)
                     SELECT $1::uuid, u::uuid, $2::uuid FROM unnest($3::text[]) u ON CONFLICT DO NOTHING",
                )
                .bind(&room_id)
                .bind(&actor)
                .bind(&keep)
                .execute(&mut *tx)
                .await?;
            }
            let mut details = Map::new();
            if let Some(t) = &title {
                details.insert(
                    "title".into(),
                    json!({ "previousValue": access.room.title, "newValue": t }),
                );
            }
            if changed {
                details.insert(
                    "visibility".into(),
                    json!({ "previousValue": access.room.visibility, "newValue": visibility }),
                );
            }
            audit(
                &mut tx,
                &actor,
                "space_content_changed",
                &id,
                Some(("room", &room_id)),
                Value::Object(details),
            )
            .await?;
            tx.commit().await?;
            let warning = if changed {
                on_room_access_changed(&sp, &room_id).await.err()
            } else {
                None
            };
            let mut c = sp.db.acquire().await?;
            let Some(room) = load_room(&mut c, &room_id).await? else {
                return refuse("not_found", "Room not found");
            };
            let mut view = room.view(0, is_muted(&sp, &room_id, &actor).await?);
            if let Some(w) = warning {
                view["warning"] = json!(w);
            }
            Ok(Reply::ok(view))
        }
        .await,
    )
}

// ── modes and feedback (listen.ts) ───────────────────────────────────────

/// `readMode`.
async fn read_mode(sp: &Sp<'_>, room: &str) -> Out<Value> {
    type ModeRow = (
        String,
        Option<i16>,
        Option<i16>,
        String,
        i16,
        i16,
        Option<String>,
        bool,
    );
    let row: Option<ModeRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT mode, quiet_hours_start, quiet_hours_end, timezone, max_unprompted_per_day,
           min_minutes_between, {}, listen_in FROM room_modes WHERE session_id = $1::uuid LIMIT 1",
        iso("last_unprompted_at")
    )))
    .bind(room)
    .fetch_optional(sp.db)
    .await?;
    let (up, down): (i32, i32) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE value = 1)::int, count(*) FILTER (WHERE value = -1)::int
         FROM room_feedback WHERE session_id = $1::uuid",
    )
    .bind(room)
    .fetch_one(sp.db)
    .await?;
    let (mode, qs, qe, tz, max, min, last, listen_in) = row.unwrap_or_else(|| {
        (
            "mention".into(),
            None,
            None,
            "UTC".into(),
            8,
            60,
            None,
            true,
        )
    });
    Ok(json!({
        "roomId": room, "mode": mode, "quietHoursStart": qs, "quietHoursEnd": qe, "timezone": tz,
        "maxUnpromptedPerDay": max, "minMinutesBetween": min, "lastUnpromptedAt": last,
        "listenIn": listen_in, "feedback": { "up": up, "down": down },
    }))
}

/// `GET /api/spaces/{id}/rooms/{roomId}/mode`: `getRoomMode`.
pub(crate) async fn mode(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            require_room(&sp, &actor, &id, &room_id).await?;
            Ok(Reply::ok(read_mode(&sp, &room_id).await?))
        }
        .await,
    )
}

/// `t.Integer({ minimum, maximum })`, optionally nullable.
fn integer(
    b: &Map<String, Value>,
    key: &str,
    (min, max): (i64, i64),
    nullable: bool,
) -> Out<Option<Value>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) if nullable => Ok(Some(Value::Null)),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f >= min as f64 && f <= max as f64 => {
                Ok(Some(js::number(f)))
            }
            _ => Err(Refusal::Fail(Failure::Validation("body".into()))),
        },
        Some(_) => Err(Refusal::Fail(Failure::Validation("body".into()))),
    }
}

/// `PUT /api/spaces/{id}/rooms/{roomId}/mode`: `setRoomMode`.
pub(crate) async fn set_mode(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let keys = [
                "mode",
                "quietHoursStart",
                "quietHoursEnd",
                "timezone",
                "maxUnpromptedPerDay",
                "minMinutesBetween",
                "listenIn",
            ];
            let b = object(&bytes, &keys)?;
            let listen_in = boolean(&b, "listenIn")?;
            let mode = literal(&b, "mode", &["mention", "listen", "proactive"], false)?;
            let qs = integer(&b, "quietHoursStart", (0, 23), true)?;
            let qe = integer(&b, "quietHoursEnd", (0, 23), true)?;
            let tz = string(&b, "timezone", (1, 64), false)?;
            let max = integer(&b, "maxUnpromptedPerDay", (1, 100), false)?;
            let min = integer(&b, "minMinutesBetween", (0, 1440), false)?;
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let access = require_room(&sp, &actor, &id, &room_id).await?;
            if access.room.created_by != actor && access.role != "owner" {
                return refuse(
                    "forbidden_role",
                    "Only the room's creator or a space owner can change this room",
                );
            }
            let mut c = sp.db.acquire().await?;
            if is_archived(&mut c, &id).await? {
                return refuse("archived", "This space is archived");
            }
            drop(c);
            if let Some(tz) = tz
                && !known_time_zone(sp.db, tz).await?
            {
                return refuse("invalid_input", format!("Unknown time zone: {tz}"));
            }
            let before = read_mode(&sp, &room_id).await?;
            let mut tx = sp.db.begin().await?;
            sqlx::query(
                "INSERT INTO room_modes (session_id, mode, quiet_hours_start, quiet_hours_end, timezone,
                   max_unprompted_per_day, min_minutes_between, updated_by, updated_at, listen_in)
                 VALUES ($1::uuid, COALESCE($2, 'mention'), $3::smallint, $4::smallint, COALESCE($5, 'UTC'),
                   COALESCE($6::smallint, 8), COALESCE($7::smallint, 60), $8::uuid, now(), COALESCE($11, true))
                 ON CONFLICT (session_id) DO UPDATE SET
                   mode = COALESCE($2, room_modes.mode),
                   quiet_hours_start = CASE WHEN $9 THEN $3::smallint ELSE room_modes.quiet_hours_start END,
                   quiet_hours_end = CASE WHEN $10 THEN $4::smallint ELSE room_modes.quiet_hours_end END,
                   timezone = COALESCE($5, room_modes.timezone),
                   max_unprompted_per_day = COALESCE($6::smallint, room_modes.max_unprompted_per_day),
                   min_minutes_between = COALESCE($7::smallint, room_modes.min_minutes_between),
                   listen_in = COALESCE($11, room_modes.listen_in),
                   updated_by = $8::uuid, updated_at = now()",
            )
            .bind(&room_id)
            .bind(mode)
            .bind(qs.as_ref().and_then(Value::as_i64))
            .bind(qe.as_ref().and_then(Value::as_i64))
            .bind(tz)
            .bind(max.as_ref().and_then(Value::as_i64))
            .bind(min.as_ref().and_then(Value::as_i64))
            .bind(&actor)
            .bind(qs.is_some())
            .bind(qe.is_some())
            .bind(listen_in)
            .execute(&mut *tx)
            .await?;
            audit(
                &mut tx,
                &actor,
                "space_content_changed",
                &id,
                Some(("room", &room_id)),
                json!({
                    "field": "mode",
                    "previousValue": before["mode"],
                    "newValue": mode.map_or_else(|| before["mode"].clone(), |m| json!(m)),
                    "settings": b,
                }),
            )
            .await?;
            tx.commit().await?;
            Ok(Reply::ok(read_mode(&sp, &room_id).await?))
        }
        .await,
    )
}

/// `PUT /api/spaces/{id}/rooms/{roomId}/messages/{messageId}/feedback`:
/// `rateUnpromptedPost`.
pub(crate) async fn feedback(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id, message_id)): Path<(String, String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["value"])?;
            let value = match b.get("value") {
                Some(Value::Null) => None,
                Some(Value::Number(n)) if n.as_f64() == Some(1.0) => Some(1_i16),
                Some(Value::Number(n)) if n.as_f64() == Some(-1.0) => Some(-1_i16),
                _ => return Err(Refusal::Fail(Failure::Validation("body".into()))),
            };
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let access = require_room(&sp, &actor, &id, &room_id).await?;
            if !is_uuid(&message_id) {
                return refuse("invalid_input", "Unknown message");
            }
            let post: Option<(String, Option<super::spaces::Jsonb>)> = sqlx::query_as(
                "SELECT role::text, metadata::text FROM messages WHERE id = $1::uuid AND session_id = $2::uuid LIMIT 1",
            )
            .bind(&message_id)
            .bind(&access.room.id)
            .fetch_optional(sp.db)
            .await?;
            let unprompted = post.as_ref().is_some_and(|(role, meta)| {
                role == "assistant"
                    && meta.as_ref().and_then(|m| m.get("unprompted")) == Some(&Value::Bool(true))
            });
            if !unprompted {
                return refuse(
                    "invalid_input",
                    "Only the agent's unprompted posts take feedback",
                );
            }
            match value {
                None => {
                    sqlx::query(
                        "DELETE FROM room_feedback WHERE message_id = $1::uuid AND user_id = $2::uuid",
                    )
                    .bind(&message_id)
                    .bind(&actor)
                    .execute(sp.db)
                    .await?;
                }
                Some(v) => {
                    sqlx::query(
                        "INSERT INTO room_feedback (session_id, message_id, user_id, value)
                         VALUES ($1::uuid, $2::uuid, $3::uuid, $4)
                         ON CONFLICT (message_id, user_id) DO UPDATE SET value = EXCLUDED.value, created_at = now()",
                    )
                    .bind(&room_id)
                    .bind(&message_id)
                    .bind(&actor)
                    .bind(v)
                    .execute(sp.db)
                    .await?;
                }
            }
            let mode = read_mode(&sp, &room_id).await?;
            Ok(Reply::ok(json!({ "feedback": mode["feedback"] })))
        }
        .await,
    )
}

// ── room members ─────────────────────────────────────────────────────────

/// `GET /api/spaces/{id}/rooms/{roomId}/members`: `listRoomMembers`.
pub(crate) async fn members(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let access = require_room(&sp, &actor, &id, &room_id).await?;
            let mut c = sp.db.acquire().await?;
            let guests = guests_in_rooms(&mut c, &id, std::slice::from_ref(&room_id)).await?;
            type Row = (String, String, Option<String>);
            let guest_rows: Vec<Row> = if guests.is_empty() {
                vec![]
            } else {
                sqlx::query_as(
                    "SELECT wm.user_id::text, u.username, NULL::text FROM workspace_members wm
                     JOIN users u ON u.id = wm.user_id
                     WHERE wm.workspace_id = $1::uuid AND wm.user_id::text = ANY($2) ORDER BY wm.joined_at",
                )
                .bind(&id)
                .bind(&guests)
                .fetch_all(&mut *c)
                .await?
            };
            let rows: Vec<Row> = if access.room.visibility == "private" {
                sqlx::query_as(AssertSqlSafe(format!(
                    "SELECT rm.user_id::text, u.username, {} FROM room_members rm
                     JOIN users u ON u.id = rm.user_id
                     JOIN workspace_members wm ON wm.user_id = rm.user_id AND wm.workspace_id = $2::uuid
                     WHERE rm.session_id = $1::uuid AND wm.role <> 'guest' ORDER BY rm.added_at",
                    iso("rm.added_at")
                )))
                .bind(&room_id)
                .bind(&id)
                .fetch_all(&mut *c)
                .await?
            } else {
                sqlx::query_as(
                    "SELECT wm.user_id::text, u.username, NULL::text FROM workspace_members wm
                     JOIN users u ON u.id = wm.user_id
                     WHERE wm.workspace_id = $1::uuid AND wm.role <> 'guest' ORDER BY wm.joined_at",
                )
                .bind(&id)
                .fetch_all(&mut *c)
                .await?
            };
            let members: Vec<Value> = rows
                .into_iter()
                .chain(guest_rows)
                .map(|(user_id, username, added_at)| {
                    json!({ "userId": user_id, "username": username, "addedAt": added_at })
                })
                .collect();
            Ok(Reply::ok(json!({ "members": members })))
        }
        .await,
    )
}

/// `requirePrivateManaged`.
async fn require_private_managed(sp: &Sp<'_>, actor: &str, ws: &str, room_id: &str) -> Out<Access> {
    let access = require_room(sp, actor, ws, room_id).await?;
    require_manage(&access, actor)?;
    if access.room.visibility != "private" {
        return refuse(
            "invalid_input",
            "Every member of the space is in an open room; make it private first",
        );
    }
    assert_space_open(sp, ws).await?;
    Ok(access)
}

/// `POST /api/spaces/{id}/rooms/{roomId}/members/{userId}`: `addRoomMember`.
pub(crate) async fn add_member(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id, user)): Path<(String, String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            require_private_managed(&sp, &actor, &id, &room_id).await?;
            let mut tx = sp.db.begin().await?;
            assert_space_members(&mut tx, &id, std::slice::from_ref(&user)).await?;
            let inserted: Option<String> = sqlx::query_scalar(
                "INSERT INTO room_members (session_id, user_id, added_by) VALUES ($1::uuid, $2::uuid, $3::uuid)
                 ON CONFLICT DO NOTHING RETURNING user_id::text",
            )
            .bind(&room_id)
            .bind(&user)
            .bind(&actor)
            .fetch_optional(&mut *tx)
            .await?;
            if inserted.is_some() {
                audit(
                    &mut tx,
                    &actor,
                    "space_content_changed",
                    &id,
                    Some(("room_member", &user)),
                    json!({ "roomId": room_id, "added": true }),
                )
                .await?;
            }
            tx.commit().await?;
            Ok(Reply::ok(json!({ "added": inserted.is_some() })))
        }
        .await,
    )
}

/// `DELETE /api/spaces/{id}/rooms/{roomId}/members/{userId}`:
/// `removeRoomMember`, `not_found` when there was nobody to remove.
pub(crate) async fn remove_member(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id, user)): Path<(String, String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let access = require_private_managed(&sp, &actor, &id, &room_id).await?;
            if user == access.room.created_by {
                return refuse("invalid_input", "The room's creator stays in the room");
            }
            if !is_uuid(&user) {
                return refuse("not_found", "Member not found");
            }
            let mut tx = sp.db.begin().await?;
            let deleted: Option<String> = sqlx::query_scalar(
                "DELETE FROM room_members WHERE session_id = $1::uuid AND user_id = $2::uuid RETURNING user_id::text",
            )
            .bind(&room_id)
            .bind(&user)
            .fetch_optional(&mut *tx)
            .await?;
            if deleted.is_none() {
                return refuse("not_found", "Member not found");
            }
            audit(
                &mut tx,
                &actor,
                "space_content_changed",
                &id,
                Some(("room_member", &user)),
                json!({ "roomId": room_id, "removed": true }),
            )
            .await?;
            tx.commit().await?;
            let mut body = json!({ "removed": true });
            if let Err(w) = on_room_access_changed(&sp, &room_id).await {
                body["warning"] = json!(w);
            }
            Ok(Reply::ok(body))
        }
        .await,
    )
}

/// `PATCH /api/spaces/{id}/rooms/{roomId}/me`: mute and read position.
pub(crate) async fn me(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, room_id)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["muted", "lastReadMessageId"])?;
            let muted = boolean(&b, "muted")?;
            let last = string(&b, "lastReadMessageId", (0, usize::MAX), false)?.map(str::to_owned);
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            if muted.is_none() && last.is_none() {
                return refuse("invalid_input", "Nothing to change");
            }
            if let Some(muted) = muted {
                require_room(&sp, &actor, &id, &room_id).await?;
                sqlx::query(
                    "INSERT INTO room_reads (session_id, user_id, muted) VALUES ($1::uuid, $2::uuid, $3)
                     ON CONFLICT (session_id, user_id) DO UPDATE SET muted = EXCLUDED.muted",
                )
                .bind(&room_id)
                .bind(&actor)
                .bind(muted)
                .execute(sp.db)
                .await?;
            }
            if let Some(message) = last {
                require_room(&sp, &actor, &id, &room_id).await?;
                if !is_uuid(&message) {
                    return refuse("invalid_input", "Unknown message");
                }
                let found: Option<i32> = sqlx::query_scalar(
                    "SELECT 1 FROM messages WHERE id = $1::uuid AND session_id = $2::uuid LIMIT 1",
                )
                .bind(&message)
                .bind(&room_id)
                .fetch_optional(sp.db)
                .await?;
                if found.is_none() {
                    return refuse("invalid_input", "Unknown message");
                }
                let mut c = sp.db.acquire().await?;
                set_read_position(&mut c, &room_id, &actor, &message).await?;
            }
            Ok(Reply::ok(json!({ "ok": true })))
        }
        .await,
    )
}

// ── space memory (spaces/memory.ts) ──────────────────────────────────────

fn memory_cols() -> String {
    format!(
        "e.id::text, e.workspace_id::text, e.body, e.author_kind, e.author_user_id::text, e.session_id::text, {}, {}, e.retracted_by::text",
        iso("e.created_at"),
        iso("e.retracted_at")
    )
}

async fn assert_writable(sp: &Sp<'_>, actor: &str, ws: &str) -> Out<()> {
    require_can(membership_of(sp, actor, ws).await?, "write")?;
    let mut c = sp.db.acquire().await?;
    if is_archived(&mut c, ws).await? {
        return refuse("archived", "This space is archived");
    }
    Ok(())
}

/// `GET /api/spaces/{id}/memory`: `listSpaceMemory`.
pub(crate) async fn memory(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let m = require_can(membership_of(&sp, &actor, &id).await?, "read")?;
            if m.scope.is_some() {
                return refuse("forbidden_role", "Space memory is not in a guest's scope");
            }
            let entries: Vec<super::spaces::Jsonb> = if is_uuid(&id) {
                sqlx::query_scalar(AssertSqlSafe(format!(
                    "SELECT json_build_object('id', e.id, 'body', e.body, 'authorKind', e.author_kind,
                       'authorUserId', e.author_user_id, 'authorName', u.username, 'sessionId', e.session_id,
                       'createdAt', {})::text
                     FROM space_memory e LEFT JOIN users u ON u.id = e.author_user_id
                     WHERE e.workspace_id = $1::uuid AND e.retracted_at IS NULL
                     ORDER BY e.created_at DESC, e.id DESC LIMIT 200",
                    iso("e.created_at")
                )))
                .bind(&id)
                .fetch_all(sp.db)
                .await?
            } else {
                vec![]
            };
            Ok(Reply::ok(json!({ "entries": entries.into_iter().map(|e| e.0).collect::<Vec<_>>() })))
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/memory`: `addSpaceMemory`.
pub(crate) async fn add_memory(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["body"])?;
            let body = string(&b, "body", (1, 500), true)?.unwrap_or_default();
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let text = js_trim(body);
            if text.is_empty() || js::utf16_len(text) > 500 {
                return refuse("invalid_input", "A space memory entry is 1–500 characters");
            }
            assert_writable(&sp, &actor, &id).await?;
            let mut tx = sp.db.begin().await?;
            type Row = (
                String,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                String,
                Option<String>,
                Option<String>,
            );
            let r: Row = sqlx::query_as(AssertSqlSafe(format!(
                "INSERT INTO space_memory AS e (workspace_id, body, author_kind, author_user_id, session_id)
                 VALUES ($1::uuid, $2, 'member', $3::uuid, NULL) RETURNING {}",
                memory_cols()
            )))
            .bind(&id)
            .bind(text)
            .bind(&actor)
            .fetch_one(&mut *tx)
            .await?;
            audit(
                &mut tx,
                &actor,
                "space_content_changed",
                &id,
                Some(("space_memory", &r.0)),
                json!({ "added": true, "authorKind": "member" }),
            )
            .await?;
            tx.commit().await?;
            Ok(Reply::status(
                StatusCode::CREATED,
                json!({
                    "id": r.0, "workspaceId": r.1, "body": r.2, "authorKind": r.3, "authorUserId": r.4,
                    "sessionId": r.5, "createdAt": r.6, "retractedAt": r.7, "retractedBy": r.8,
                }),
            ))
        }
        .await,
    )
}

/// `DELETE /api/spaces/{id}/memory/{entryId}`: `retractSpaceMemory`.
pub(crate) async fn retract_memory(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, entry)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            assert_writable(&sp, &actor, &id).await?;
            if !is_uuid(&entry) {
                return refuse("not_found", "Entry not found");
            }
            let mut tx = sp.db.begin().await?;
            let row: Option<String> = sqlx::query_scalar(
                "UPDATE space_memory SET retracted_at = now(), retracted_by = $3::uuid
                 WHERE id = $1::uuid AND workspace_id = $2::uuid AND retracted_at IS NULL RETURNING id::text",
            )
            .bind(&entry)
            .bind(&id)
            .bind(&actor)
            .fetch_optional(&mut *tx)
            .await?;
            if row.is_none() {
                return refuse("not_found", "Entry not found");
            }
            audit(
                &mut tx,
                &actor,
                "space_content_changed",
                &id,
                Some(("space_memory", &entry)),
                json!({ "retracted": true }),
            )
            .await?;
            tx.commit().await?;
            Ok(Reply::ok(json!({ "ok": true })))
        }
        .await,
    )
}

// ── events, presence, access changes (events.ts, presence.ts, membership.ts)

/// `eventMessage`.
pub(crate) fn event_message(kind: &str, payload: Value, session_id: Option<&str>) -> Value {
    // `randomBytes(12).toString('hex')`; the OS RNG does not fail in practice.
    let id = octipus_security::crypto::generate_token::<12>().unwrap_or_default();
    let mut event = json!({
        "id": id,
        "type": kind,
        "source": "rooms",
        "timestamp": chrono::Utc::now().timestamp_millis(),
        "payload": payload,
    });
    if let Some(s) = session_id {
        event["sessionId"] = json!(s);
    }
    json!({ "type": "event", "event": event })
}

/// `publishRoomEvent`: to the connections granted `room:<id>`.
pub(crate) fn publish_room_event(sp: &Sp<'_>, room: &str, kind: &str, payload: Value) {
    if let Some(gw) = sp.gateway() {
        gw.publish_to_resource(
            &format!("room:{room}"),
            &event_message(kind, payload, Some(room)),
        );
    }
}

/// `publishRoomPresence`.
pub(crate) async fn publish_room_presence(sp: &Sp<'_>, room: &str) -> Out<()> {
    let Some(gw) = sp.gateway() else {
        return Ok(());
    };
    let resource = format!("room:{room}");
    let users = dedupe(
        gw.active_connections()
            .into_iter()
            .filter(|c| c.resources.contains(&resource))
            .map(|c| c.user_id),
    );
    let mut c = sp.db.acquire().await?;
    let labels = user_labels(&mut c, &users).await?;
    let members: Vec<Value> = users
        .iter()
        .map(|u| {
            let name = labels.iter().find(|(id, ..)| id == u).map(|(_, n, _)| n);
            json!({ "userId": u, "username": name })
        })
        .collect();
    publish_room_event(
        sp,
        room,
        "room.presence",
        json!({ "roomId": room, "members": members }),
    );
    Ok(())
}

/// `pruneRoomSubscription`: drop `room:<id>` from a connection and tell it.
fn prune_room_subscription(sp: &Sp<'_>, connection: &str, room: &str) {
    let Some(gw) = sp.gateway() else {
        return;
    };
    let resource = format!("room:{room}");
    let removed = gw
        .with_context(connection, |ctx| {
            let removed = ctx.resources.remove(&resource);
            if removed {
                let here = ctx.metadata.get("presenceWhere").is_some_and(|w| {
                    w.get("kind").and_then(Value::as_str) == Some("room")
                        && w.get("id").and_then(Value::as_str) == Some(room)
                });
                if here {
                    ctx.metadata.remove("presenceWhere");
                }
            }
            removed
        })
        .unwrap_or(false);
    if removed {
        gw.send_to_connection(
            connection,
            &event_message(
                "room.removed",
                json!({ "roomId": room, "reason": REMOVED }),
                Some(room),
            ),
        );
    }
}

/// `onRoomAccessChanged`, the gateway part: subscribers who lost the room
/// are pruned, then presence goes out. `Err` names the failed steps.
// ponytail: queued and running turns, approvals and permission requests of
// the evicted member are Node's in-process state until the cutover.
async fn on_room_access_changed(sp: &Sp<'_>, room: &str) -> Result<(), String> {
    let run = async {
        let Some(gw) = sp.gateway() else {
            return Out::Ok(());
        };
        let resource = format!("room:{room}");
        let mut c = sp.db.acquire().await?;
        for ctx in gw
            .active_connections()
            .into_iter()
            .filter(|c| c.resources.contains(&resource))
        {
            if room_access(&mut c, sp.hosts(), &ctx.user_id, room)
                .await?
                .is_none()
            {
                prune_room_subscription(sp, &ctx.connection_id, room);
            }
        }
        drop(c);
        publish_room_presence(sp, room).await
    };
    run.await
        .map_err(|_| "Room access change: prune subscriptions failed".to_owned())
}

/// `onRoomsMembershipChanged`, the gateway part: `user`'s subscriptions to
/// rooms of `ws` they lost, and to the space when no longer a member.
pub(crate) async fn on_rooms_membership_changed(sp: &Sp<'_>, ws: &str, user: &str) -> Out<()> {
    let Some(gw) = sp.gateway() else {
        return Ok(());
    };
    let conns = gw.connections_by_user(user);
    if conns.is_empty() {
        return Ok(());
    }
    let mut c = sp.db.acquire().await?;
    let rooms: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM sessions WHERE workspace_id = $1::uuid AND kind = 'room'",
    )
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    for room in rooms {
        let resource = format!("room:{room}");
        let subscribed: Vec<&str> = conns
            .iter()
            .filter(|ctx| ctx.resources.contains(&resource))
            .map(|ctx| ctx.connection_id.as_str())
            .collect();
        if subscribed.is_empty()
            || room_access(&mut c, sp.hosts(), user, &room)
                .await?
                .is_some()
        {
            continue;
        }
        for id in subscribed {
            prune_room_subscription(sp, id, &room);
        }
        publish_room_presence(sp, &room).await?;
    }
    if membership(&mut c, sp.hosts(), user, ws, Read::default())
        .await?
        .is_none()
    {
        let resource = format!("space:{ws}");
        for ctx in &conns {
            gw.with_context(&ctx.connection_id, |x| x.resources.remove(&resource));
        }
    }
    drop(c);
    publish_space_presence(sp, ws).await
}

/// `publishSpacePresence`: per recipient, the members online in the space
/// (a guest: those of their rooms) and where they are, when the recipient
/// may see that place.
// ponytail: places are rooms; open notes join when the document hub is
// ported (Node's `getDocHub`).
pub(crate) async fn publish_space_presence(sp: &Sp<'_>, ws: &str) -> Out<()> {
    let Some(gw) = sp.gateway() else {
        return Ok(());
    };
    let resource = format!("space:{ws}");
    let conns: Vec<_> = gw
        .active_connections()
        .into_iter()
        .filter(|c| c.resources.contains(&resource))
        .collect();
    if conns.is_empty() {
        return Ok(());
    }
    // userId → newest place (room id, at).
    let mut online: Vec<(String, Option<(String, f64)>)> = vec![];
    for ctx in &conns {
        let place = ctx.metadata.get("presenceWhere").and_then(|w| {
            (w.get("spaceId").and_then(Value::as_str) == Some(ws)
                && w.get("kind").and_then(Value::as_str) == Some("room"))
            .then(|| {
                (
                    w.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                    w.get("at").and_then(Value::as_f64).unwrap_or(0.0),
                )
            })
        });
        match online.iter_mut().find(|(u, _)| *u == ctx.user_id) {
            None => online.push((ctx.user_id.clone(), place)),
            Some((_, current)) => {
                if let Some(p) = place
                    && current.as_ref().is_none_or(|c| p.1 > c.1)
                {
                    *current = Some(p);
                }
            }
        }
    }
    let mut c = sp.db.acquire().await?;
    let ids: Vec<String> = online.iter().map(|(u, _)| u.clone()).collect();
    let labels = user_labels(&mut c, &ids).await?;
    for recipient in &conns {
        let m = membership(&mut c, sp.hosts(), &recipient.user_id, ws, Read::default()).await?;
        let audience = match &m {
            None => Some(vec![]),
            Some(m) => match &m.scope {
                Some(scope) => {
                    Some(members_visible_to_guest(&mut c, ws, &recipient.user_id, scope).await?)
                }
                None => None,
            },
        };
        let mut members = vec![];
        for (user, place) in &online {
            if audience.as_ref().is_some_and(|a| !a.contains(user)) {
                continue;
            }
            let name = labels.iter().find(|(id, ..)| id == user).map(|(_, n, _)| n);
            let mut entry = json!({ "userId": user, "username": name });
            if let Some((room, _)) = place {
                let seen = match load_room(&mut c, room).await? {
                    Some(r) if r.workspace_id == ws => {
                        access_to_room(&mut c, sp.hosts(), &recipient.user_id, &r)
                            .await?
                            .is_some()
                    }
                    _ => false,
                };
                if seen {
                    entry["where"] = json!({ "kind": "room", "id": room });
                }
            }
            members.push(entry);
        }
        gw.send_to_connection(
            &recipient.connection_id,
            &event_message(
                "space.presence",
                json!({ "spaceId": ws, "members": members }),
                None,
            ),
        );
    }
    Ok(())
}

// ── gateway frames (src/core/gateway/room-handlers.ts) ───────────────────

/// `ROOM_FRAME_TYPES`.
const ROOM_FRAMES: [&str; 7] = [
    "space.subscribe",
    "room.subscribe",
    "room.unsubscribe",
    "room.post",
    "room.read",
    "room.typing",
    "room.cancel_queued",
];

type FrameQueues = Arc<std::sync::Mutex<std::collections::HashMap<String, FrameTx>>>;
type FrameTx = tokio::sync::mpsc::UnboundedSender<(ConnectionContext, Value)>;

/// The c2s handler of the dark gateway for space and room frames
/// (`handleRoomFrame`). Every other type gets Node's `NO_HANDLER` until the
/// message-handler item (d402553c) installs the full dispatcher.
pub(crate) struct RoomFrames {
    state: std::sync::Weak<AppState>,
    /// Per connection, the frames waiting: one worker each runs them in
    /// arrival order (Node's per-connection promise chain) and exits when
    /// its queue is empty.
    queues: FrameQueues,
}

impl RoomFrames {
    pub(crate) fn new(state: &Arc<AppState>) -> Self {
        Self {
            state: Arc::downgrade(state),
            queues: FrameQueues::default(),
        }
    }
}

fn queues_of(
    q: &FrameQueues,
) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, FrameTx>> {
    q.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl MessageHandler for RoomFrames {
    fn handle(
        &self,
        gateway: &Arc<Gateway>,
        connection_id: &str,
        context: &ConnectionContext,
        message: Value,
    ) -> Option<BoxFut<'static, Result<(), String>>> {
        let kind = message["type"].as_str().unwrap_or_default();
        if !ROOM_FRAMES.contains(&kind) {
            gateway.send_to_connection(
                connection_id,
                &frame_error(
                    "NO_HANDLER",
                    &format!("No handler for message type: {kind}"),
                ),
            );
            return None;
        }
        let mut queues = queues_of(&self.queues);
        if let Some(tx) = queues.get(connection_id)
            && tx.send((context.clone(), message.clone())).is_ok()
        {
            return None;
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // A fresh receiver is open: the send cannot fail.
        let _ = tx.send((context.clone(), message));
        queues.insert(connection_id.to_owned(), tx);
        drop(queues);
        tokio::spawn(drain_frames(
            self.state.clone(),
            Arc::clone(&self.queues),
            Arc::clone(gateway),
            connection_id.to_owned(),
            rx,
        ));
        None
    }
}

/// Run one connection's frames in order; leave when none is waiting.
async fn drain_frames(
    state: std::sync::Weak<AppState>,
    queues: FrameQueues,
    gw: Arc<Gateway>,
    id: String,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<(ConnectionContext, Value)>,
) {
    loop {
        let next = match rx.try_recv() {
            Ok(next) => next,
            Err(_) => {
                // Checked again under the lock `handle` sends under: no
                // frame lands in a queue nobody drains.
                let mut q = queues_of(&queues);
                match rx.try_recv() {
                    Ok(next) => next,
                    Err(_) => {
                        q.remove(&id);
                        return;
                    }
                }
            }
        };
        let Some(state) = state.upgrade() else { return };
        run_frame(&state, &gw, &id, &next.0, &next.1).await;
    }
}

fn frame_error(code: &str, message: &str) -> Value {
    json!({ "type": "error", "code": code, "message": message })
}

/// `runFrame`: a `SpaceError` becomes its code, anything else `ROOM_ERROR`.
async fn run_frame(
    state: &Arc<AppState>,
    gw: &Gateway,
    id: &str,
    ctx: &ConnectionContext,
    m: &Value,
) {
    let out = async {
        let sp = Sp::new(state).await?;
        let field = |k: &str| m[k].as_str().unwrap_or_default().to_owned();
        match m["type"].as_str().unwrap_or_default() {
            "space.subscribe" => space_subscribe(&sp, gw, id, ctx, &field("spaceId")).await,
            "room.subscribe" => {
                let after = m["afterMessageId"].as_str().map(str::to_owned);
                room_subscribe(&sp, gw, id, ctx, &field("roomId"), after).await
            }
            "room.unsubscribe" => room_unsubscribe(&sp, gw, id, &field("roomId")).await,
            "room.post" => room_post(state, &sp, gw, id, ctx, m).await,
            "room.read" => room_read(&sp, ctx, &field("roomId"), &field("messageId")).await,
            "room.typing" => room_typing(&sp, gw, id, ctx, &field("roomId")).await,
            "room.cancel_queued" => {
                room_cancel_queued(&sp, gw, id, ctx, &field("roomId"), &field("messageId")).await
            }
            _ => Ok(()),
        }
    }
    .await;
    match out {
        Ok(()) => {}
        Err(Refusal::Space(code, message)) => {
            let code = if code == "not_found" {
                "NOT_FOUND".to_owned()
            } else {
                code.to_uppercase()
            };
            gw.send_to_connection(id, &frame_error(&code, &message));
        }
        Err(Refusal::Reply(_)) => {
            gw.send_to_connection(id, &frame_error("ROOM_ERROR", "Room frame failed"));
        }
        Err(Refusal::Fail(err)) => {
            tracing::error!(%err, connection_id = id, kind = m["type"].as_str(), "Room frame failed");
            gw.send_to_connection(id, &frame_error("ROOM_ERROR", &err.to_string()));
        }
    }
}

fn forbidden(gw: &Gateway, id: &str, resource: &str) {
    gw.send_to_connection(
        id,
        &frame_error(
            "FORBIDDEN",
            &format!("Not allowed to subscribe to {resource}"),
        ),
    );
}

/// `setPresenceWhere`: the place this connection is in (a room of `ws`), or
/// none; then `ws`'s presence goes out.
async fn set_presence_where(
    sp: &Sp<'_>,
    gw: &Gateway,
    id: &str,
    ws: Option<&str>,
    room: Option<&str>,
) -> Out<()> {
    gw.with_context(id, |c| match room {
        Some(room) => {
            let at = chrono::Utc::now().timestamp_millis();
            c.metadata.insert(
                "presenceWhere".into(),
                json!({ "kind": "room", "id": room, "spaceId": ws, "at": at }),
            );
        }
        None => {
            c.metadata.remove("presenceWhere");
        }
    });
    match ws {
        Some(ws) => publish_space_presence(sp, ws).await,
        None => Ok(()),
    }
}

async fn space_subscribe(
    sp: &Sp<'_>,
    gw: &Gateway,
    id: &str,
    ctx: &ConnectionContext,
    ws: &str,
) -> Out<()> {
    let resource = format!("space:{ws}");
    if membership_of(sp, &ctx.user_id, ws).await?.is_none() {
        forbidden(gw, id, &resource);
        return Ok(());
    }
    gw.with_context(id, |c| c.resources.insert(resource.clone()));
    gw.send_to_connection(
        id,
        &json!({ "type": "subscribed", "resources": [resource] }),
    );
    publish_space_presence(sp, ws).await
}

// ponytail: Node keeps an in-process membership version per subscribe so
// `room.typing` can skip the database; Rust reads the access on every typing
// frame instead (same answer, one query more). The turn strip (`room.turn`
// snapshot) is Node's queue until the cutover: Rust's is always empty.
async fn room_subscribe(
    sp: &Sp<'_>,
    gw: &Gateway,
    id: &str,
    ctx: &ConnectionContext,
    room: &str,
    after: Option<String>,
) -> Out<()> {
    let resource = format!("room:{room}");
    let mut c = sp.db.acquire().await?;
    let Some(access) = room_access(&mut c, sp.hosts(), &ctx.user_id, room).await? else {
        forbidden(gw, id, &resource);
        return Ok(());
    };
    gw.with_context(id, |x| x.resources.insert(resource.clone()));
    // Read again now that the connection is in the resource: an access change
    // that pruned the room's subscribers in between did not see it.
    if room_access(&mut c, sp.hosts(), &ctx.user_id, room)
        .await?
        .is_none()
    {
        gw.with_context(id, |x| x.resources.remove(&resource));
        forbidden(gw, id, &resource);
        return Ok(());
    }
    gw.send_to_connection(
        id,
        &json!({ "type": "subscribed", "resources": [resource] }),
    );
    if let Some(after) = after.filter(|a| !a.is_empty()) {
        let page = read_room_messages(&mut c, room, None, Some(after), Some(200)).await?;
        gw.send_to_connection(
            id,
            &json!({ "type": "room.catchup", "roomId": room, "messages": page["messages"], "hasMore": page["hasMore"] }),
        );
    }
    drop(c);
    set_presence_where(sp, gw, id, Some(&access.room.workspace_id), Some(room)).await?;
    publish_room_presence(sp, room).await
}

async fn room_unsubscribe(sp: &Sp<'_>, gw: &Gateway, id: &str, room: &str) -> Out<()> {
    let resource = format!("room:{room}");
    let Some((true, where_space)) = gw.with_context(id, |c| {
        let removed = c.resources.remove(&resource);
        let here = c.metadata.get("presenceWhere").and_then(|w| {
            (w.get("kind").and_then(Value::as_str) == Some("room")
                && w.get("id").and_then(Value::as_str) == Some(room))
            .then(|| w.get("spaceId").and_then(Value::as_str).map(str::to_owned))
        });
        (removed, here)
    }) else {
        return Ok(());
    };
    if let Some(where_space) = where_space {
        let mut c = sp.db.acquire().await?;
        let ws = load_room(&mut c, room)
            .await?
            .map(|r| r.workspace_id)
            .or(where_space);
        drop(c);
        set_presence_where(sp, gw, id, ws.as_deref(), None).await?;
    }
    publish_room_presence(sp, room).await
}

/// `roomPost`: a command answered to the poster, or a post (queued for the
/// agent when it asks Octipus), answered with `room.posted`.
async fn room_post(
    state: &Arc<AppState>,
    sp: &Sp<'_>,
    gw: &Gateway,
    id: &str,
    ctx: &ConnectionContext,
    m: &Value,
) -> Out<()> {
    let room = m["roomId"].as_str().unwrap_or_default();
    let content = js_trim(m["content"].as_str().unwrap_or_default());
    let client_id = m["clientId"].as_str();
    if ctx.client_type == "peer" {
        // ponytail: a post of another install's member (`remoteRoomPost`:
        // input guard, hourly caps, agent label) is federation's; refused
        // until that port lands.
        return refuse(
            "unavailable",
            "Posts from another install are not accepted by this server yet",
        );
    }
    if content.starts_with('/') {
        let answer = queue::command(state, sp, room, &ctx.user_id, content).await?;
        if answer == "Room not found." {
            gw.send_to_connection(id, &frame_error("NOT_FOUND", "Room not found"));
            return Ok(());
        }
        // Node's key order: `{ type, roomId, messageId, clientId?, commandResult }`.
        let mut posted = json!({ "type": "room.posted", "roomId": room, "messageId": "" });
        if let Some(cid) = client_id {
            posted["clientId"] = json!(cid);
        }
        posted["commandResult"] = json!(answer);
        gw.send_to_connection(id, &posted);
        return Ok(());
    }
    let mut c = sp.db.acquire().await?;
    let access = room_access(&mut c, sp.hosts(), &ctx.user_id, room).await?;
    drop(c);
    let Some(access) = access else {
        return refuse("not_found", "Room not found");
    };
    let inline = m
        .get("inlineUi")
        .filter(|v| !v.is_null())
        .map(|v| v["action"].clone());
    let body = post_and_queue(
        state,
        sp,
        &access,
        &ctx.user_id,
        content,
        client_id,
        m["addressed"] == Value::Bool(true),
        inline.as_ref(),
    )
    .await?;
    let mut posted =
        json!({ "type": "room.posted", "roomId": room, "messageId": body["messageId"] });
    for key in ["clientId", "queuedPosition", "notQueued", "delivery"] {
        if let Some(v) = body.get(key) {
            posted[key] = v.clone();
        }
    }
    gw.send_to_connection(id, &posted);
    Ok(())
}

/// `markRoomRead` + `room.read`.
async fn room_read(sp: &Sp<'_>, ctx: &ConnectionContext, room: &str, message: &str) -> Out<()> {
    let mut c = sp.db.acquire().await?;
    if room_access(&mut c, sp.hosts(), &ctx.user_id, room)
        .await?
        .is_none()
    {
        return refuse("not_found", "Room not found");
    }
    if !is_uuid(message) {
        return refuse("invalid_input", "Unknown message");
    }
    let found: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM messages WHERE id = $1::uuid AND session_id = $2::uuid LIMIT 1",
    )
    .bind(message)
    .bind(room)
    .fetch_optional(&mut *c)
    .await?;
    if found.is_none() {
        return refuse("invalid_input", "Unknown message");
    }
    set_read_position(&mut c, room, &ctx.user_id, message).await?;
    publish_room_event(
        sp,
        room,
        "room.read",
        json!({ "roomId": room, "userId": ctx.user_id, "messageId": message }),
    );
    Ok(())
}

async fn room_typing(
    sp: &Sp<'_>,
    gw: &Gateway,
    id: &str,
    ctx: &ConnectionContext,
    room: &str,
) -> Out<()> {
    let resource = format!("room:{room}");
    // The live context: a prune since this frame was queued counts.
    if !gw
        .with_context(id, |c| c.resources.contains(&resource))
        .unwrap_or(false)
    {
        gw.send_to_connection(id, &frame_error("FORBIDDEN", "Subscribe to the room first"));
        return Ok(());
    }
    let mut c = sp.db.acquire().await?;
    if load_room(&mut c, room).await?.is_none() {
        return Ok(());
    }
    if room_access(&mut c, sp.hosts(), &ctx.user_id, room)
        .await?
        .is_none()
    {
        drop(c);
        prune_room_subscription(sp, id, room);
        return Ok(());
    }
    let labels = user_labels(&mut c, std::slice::from_ref(&ctx.user_id)).await?;
    let username = labels.into_iter().next().map(|(_, name, _)| name);
    publish_room_event(
        sp,
        room,
        "room.typing",
        json!({ "roomId": room, "userId": ctx.user_id, "username": username }),
    );
    Ok(())
}

/// `room.cancel_queued`: your own request; an editor+ may cancel anyone's.
async fn room_cancel_queued(
    sp: &Sp<'_>,
    gw: &Gateway,
    id: &str,
    ctx: &ConnectionContext,
    room: &str,
    message: &str,
) -> Out<()> {
    let mut c = sp.db.acquire().await?;
    let Some(access) = room_access(&mut c, sp.hosts(), &ctx.user_id, room).await? else {
        gw.send_to_connection(id, &frame_error("NOT_FOUND", "Room not found"));
        return Ok(());
    };
    if !queue::cancel_queued(
        sp.state,
        room,
        message,
        &ctx.user_id,
        can(Some(&access.role), "write"),
    ) {
        gw.send_to_connection(
            id,
            &frame_error(
                "NOT_QUEUED",
                "That request is not waiting (it already started, finished, or is not yours)",
            ),
        );
    }
    Ok(())
}

// ── time zones ───────────────────────────────────────────────────────────

pub(crate) async fn known_time_zone(db: &PgPool, zone: &str) -> Result<bool, sqlx::Error> {
    if let Some(offset) = zone.strip_prefix(['+', '-']) {
        let digits = offset.replace(':', "");
        let compact = offset.len() == digits.len();
        let shape = (compact && matches!(digits.len(), 2 | 4))
            || (offset.len() == 5 && offset.as_bytes().get(2) == Some(&b':') && digits.len() == 4);
        return Ok(shape
            && digits.bytes().all(|c| c.is_ascii_digit())
            && digits[..2].parse::<u8>().is_ok_and(|hours| hours < 24)
            && (digits.len() == 2 || digits[2..].parse::<u8>().is_ok_and(|minutes| minutes < 60)));
    }
    let lower = zone.to_ascii_lowercase();
    if matches!(lower.as_str(), "localtime" | "posixrules")
        || lower.starts_with("posix/")
        || lower.starts_with("right/")
    {
        return Ok(false);
    }
    if matches!(lower.as_str(), "est" | "cst" | "mst" | "pst" | "hst") {
        return Ok(true);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_timezone_names WHERE lower(name) = $1)")
        .bind(lower)
        .fetch_one(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_metadata_rejects_bad_shapes_and_preserves_valid_actions() {
        let view = |metadata| {
            message_view(
                (
                    "m".into(),
                    "r".into(),
                    "assistant".into(),
                    "hi".into(),
                    None,
                    None,
                    "t".into(),
                    Some(crate::routes::spaces::Jsonb(metadata)),
                ),
                None,
            )
        };
        let invalid = view(json!({
            "clientId": 1, "replyTo": null, "requesterId": [], "addressed": "true",
            "unprompted": false, "agent": 1, "kind": "other",
            "inlineUiAction": {"blockId": "b", "name": "n", "context": []},
            "companion": {"ownerUserId": "u", "ownerName": 1, "name": "n"}
        }));
        assert_eq!(invalid["metadata"], json!({}));
        assert_eq!(invalid["authorName"], Value::Null);
        let valid = json!({
            "kind": "progress", "unprompted": true, "agent": true,
            "clientId": "c", "replyTo": "m", "requesterId": "u", "addressed": false,
            "inlineUiAction": {"blockId": "b", "name": "n", "context": {"value": 0}},
            "companion": {"ownerUserId": "u", "ownerName": "o", "name": "n",
                          "appearance": {"form": "ink", "color": "blue"}}
        });
        assert_eq!(view(valid.clone())["metadata"], valid);
        assert_eq!(view(Value::Null)["metadata"], json!({}));
    }

    #[test]
    fn events_have_nodes_frame_shape() {
        let f = event_message(
            "room.removed",
            json!({ "roomId": "r", "reason": REMOVED }),
            Some("r"),
        );
        let e = &f["event"];
        assert_eq!(f["type"], "event");
        assert_eq!(e["type"], "room.removed");
        assert_eq!(e["source"], "rooms");
        assert_eq!(e["sessionId"], "r");
        assert_eq!(
            e["payload"]["reason"],
            "You no longer have access to this room."
        );
        assert!(e["timestamp"].is_i64());
        let id = e["id"].as_str().unwrap_or_default();
        assert!(id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let space = event_message("space.presence", json!({}), None);
        assert!(space["event"].get("sessionId").is_none());
    }

    #[test]
    fn commands_answer_like_node() {
        assert!(run_room_command("/help").starts_with("Room commands:\n  /status"));
        assert_eq!(
            run_room_command("/Voice on"),
            "Voice mode is not available in a room."
        );
        assert_eq!(
            run_room_command("/nope"),
            "/nope is not available in a room. Type /help for the room's commands."
        );
    }

    #[test]
    fn queue_commands_match_whole_tokens_and_js_whitespace() {
        for content in [
            "/status",
            "/STOP queue",
            "/cancel\tall",
            "/stop\u{feff}queue",
            "\u{feff}/Clear\u{a0}now",
            "/compact",
        ] {
            assert!(
                ["status", "cancel", "stop", "clear", "compact"]
                    .contains(&command_name(content).as_str()),
                "{content:?}"
            );
        }
        for content in [
            "/",
            "/help",
            "/stopper",
            "/status-now",
            "/cancelled",
            "/clearance",
            "/compaction",
            "/stop\u{85}queue",
        ] {
            assert!(
                !["status", "cancel", "stop", "clear", "compact"]
                    .contains(&command_name(content).as_str()),
                "{content:?}"
            );
        }
    }

    #[test]
    fn message_view_keeps_only_known_metadata() {
        let row: MessageRow = (
            "m".into(),
            "r".into(),
            "user".into(),
            "hi".into(),
            Some("u".into()),
            None,
            "t".into(),
            Some(crate::routes::spaces::Jsonb(
                json!({ "clientId": "c", "addressed": false, "secret": 1, "unprompted": false,
                "companion": { "ownerUserId": "u", "ownerName": "a", "name": "b", "appearance": { "form": "ink", "color": "red" } } }),
            )),
        );
        let v = message_view(row, Some("anna".into()));
        assert_eq!(
            v["metadata"],
            json!({ "clientId": "c", "addressed": false,
                "companion": { "ownerUserId": "u", "ownerName": "a", "name": "b" } })
        );
        assert_eq!(v["authorName"], "anna");
    }
}
