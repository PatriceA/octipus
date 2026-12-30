//! Shared spaces, dark (3j-3b-4): `/api/spaces/**` (`spaceRoutes`,
//! src/api/routes/spaces.ts) and `/api/invites/**` (`inviteRoutes`) over the
//! space service (src/core/spaces/service.ts, invites.ts, funding.ts,
//! github-token.ts, the space part of src/security/spend-budgets.ts) and the
//! role table of src/security/space-access.ts.
//!
//! Archive, restore and purge run with the Rust document hub, agent manager
//! and storage. Every request is answered here; the room queue and agent
//! turns are in `rooms`.
//!
//! Every function reads the actor's membership from the database and writes
//! one audit row per change in the change's transaction, like Node. The
//! follow-ups of a membership change that touch only the database run here
//! ([`after_membership_change`]); the ones on Node's in-process agents,
//! approvals and live documents belong to the cutover.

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
use axum::http::{Method, StatusCode};
use octipus_models::js;
use octipus_security::crypto::{generate_token, js_trim, sha256_hex};
use octipus_security::vault::VaultKeyRow;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};

use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply};

#[path = "space_purge.rs"]
mod space_purge;

pub(crate) async fn sweep_purged_files(state: &AppState) {
    if let Err(Refusal::Fail(error)) = async {
        let sp = Sp::new(state).await?;
        space_purge::cleanup(&sp).await
    }
    .await
    {
        tracing::warn!(%error, "Purged space file sweep failed");
    }
}

// ── errors ───────────────────────────────────────────────────────────────

/// Why a space operation did not run: a `SpaceError`, a reply already made
/// (401), or a failure (500).
pub(crate) enum Refusal {
    Space(&'static str, String),
    Reply(Reply),
    Fail(Failure),
}

impl Refusal {
    /// The reason, for a caller that is no request.
    pub(crate) fn text(self) -> String {
        match self {
            Self::Space(_, m) => m,
            Self::Reply(_) => "refused".to_owned(),
            Self::Fail(f) => f.to_string(),
        }
    }
}

impl From<sqlx::Error> for Refusal {
    fn from(err: sqlx::Error) -> Self {
        Self::Fail(err.into())
    }
}

impl From<Failure> for Refusal {
    fn from(err: Failure) -> Self {
        Self::Fail(err)
    }
}

pub(crate) type Out<T> = Result<T, Refusal>;

/// `new SpaceError(code, message)`.
pub(crate) fn refuse<T>(code: &'static str, message: impl Into<String>) -> Out<T> {
    Err(Refusal::Space(code, message.into()))
}

/// `spaceErrorStatus`.
pub(crate) fn status_of(code: &str) -> StatusCode {
    match code {
        "invalid_name" | "invalid_role" | "invalid_input" => StatusCode::BAD_REQUEST,
        "not_found" => StatusCode::NOT_FOUND,
        "forbidden_role" => StatusCode::FORBIDDEN,
        "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::CONFLICT,
    }
}

/// `handle`: a `SpaceError` becomes `{ error, code }` with its status.
pub(crate) fn done(out: Out<Reply>) -> Result<Reply, Failure> {
    match out {
        Ok(reply) | Err(Refusal::Reply(reply)) => Ok(reply),
        Err(Refusal::Space(code, message)) => Ok(Reply::status(
            status_of(code),
            json!({ "error": message, "code": code }),
        )),
        Err(Refusal::Fail(f)) => Err(f),
    }
}

/// `actorOf`: the caller, or 401 `Authentication required`. An
/// impersonating request never gets here (the pipeline hands it to Node), so
/// no audit row carries `impersonatedBy`.
pub(crate) fn actor(p: &Principal) -> Out<String> {
    p.user.as_ref().map(|u| u.id.clone()).ok_or_else(|| {
        Refusal::Reply(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ))
    })
}

// ── request bodies (Elysia `t.Object`, additionalProperties false) ───────

pub(crate) fn invalid() -> Refusal {
    Refusal::Fail(Failure::Validation("body".into()))
}

/// The JSON object body with only `allowed` keys, or 422.
pub(crate) fn object(bytes: &Bytes, allowed: &[&str]) -> Out<Map<String, Value>> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) if m.keys().all(|k| allowed.contains(&k.as_str())) => Ok(m),
        _ => Err(invalid()),
    }
}

/// `t.String({ minLength, maxLength })` (UTF-16 lengths), `None` when absent
/// and optional.
pub(crate) fn string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    (min, max): (usize, usize),
    required: bool,
) -> Out<Option<&'a str>> {
    match b.get(key) {
        None if !required => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&js::utf16_len(s)) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

/// A `t.Union` of string literals.
pub(crate) fn literal<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    options: &[&str],
    required: bool,
) -> Out<Option<&'a str>> {
    match b.get(key) {
        None if !required => Ok(None),
        Some(Value::String(s)) if options.contains(&s.as_str()) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

/// `t.Optional(t.Boolean())`.
pub(crate) fn boolean(b: &Map<String, Value>, key: &str) -> Out<Option<bool>> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        _ => Err(invalid()),
    }
}

// ── roles (space-access.ts) ──────────────────────────────────────────────

/// `can(role, action)`; a missing role may do nothing.
pub(crate) fn can(role: Option<&str>, action: &str) -> bool {
    match role {
        Some("owner") => true,
        Some("editor") => matches!(
            action,
            "read" | "comment" | "write" | "run_agent" | "run_agent_write"
        ),
        Some("commenter" | "guest") => matches!(action, "read" | "comment" | "run_agent"),
        Some("viewer") => action == "read",
        _ => false,
    }
}

const ACTIONS: [&str; 8] = [
    "read",
    "comment",
    "write",
    "run_agent",
    "run_agent_write",
    "manage_members",
    "manage_invites",
    "manage_space",
];

/// `losesGrant`: going from `from` to `to` loses a grant.
fn loses_grant(from: &str, to: &str) -> bool {
    ACTIONS
        .iter()
        .any(|a| can(Some(from), a) && !can(Some(to), a))
}

/// A guest's reach (S6): rooms by id, folders by path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GuestScope {
    pub(crate) rooms: Vec<String>,
    pub(crate) folders: Vec<String>,
}

impl GuestScope {
    pub(crate) fn to_json(&self) -> Value {
        json!({ "rooms": self.rooms, "folders": self.folders })
    }
}

/// `requireCan`: `not_found` for a non-member, `forbidden_role` for a role
/// without `action`.
pub(crate) fn require_can(m: Option<Membership>, action: &str) -> Out<Membership> {
    let Some(m) = m else {
        return refuse("not_found", "Space not found");
    };
    if !can(Some(&m.role), action) {
        return refuse(
            "forbidden_role",
            format!(
                "Your role ({}) cannot {} in this space",
                m.role,
                action.replace('_', " ")
            ),
        );
    }
    Ok(m)
}

fn is_room_id(s: &str) -> bool {
    is_uuid(s)
}

/// `normalizeGuestFolder`.
fn normalize_folder(raw: &str) -> Option<String> {
    if raw.contains('\\') || raw.contains('\0') {
        return None;
    }
    let segments: Vec<&str> = js_trim(raw).split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty()
        || segments
            .iter()
            .any(|s| *s == "." || *s == ".." || js_trim(s) != *s)
    {
        return None;
    }
    let slugs: Vec<String> = segments.iter().map(|s| octipus_rag::slugify(s)).collect();
    if slugs.iter().any(|s| s.is_empty() || s.contains('/'))
        || octipus_rag::slugify(&segments.join("/")) != slugs.join("/")
    {
        return None;
    }
    let folder = segments.join("/");
    (js::utf16_len(&folder) <= 512).then_some(folder)
}

/// `parseGuestScope`: the scope as written, normalised, or `invalid_input`
/// naming the first problem in zod's words.
pub(crate) fn parse_guest_scope(input: &Value) -> Out<GuestScope> {
    let bad = |path: &str, message: &str| -> Out<GuestScope> {
        refuse(
            "invalid_input",
            if path.is_empty() {
                format!("Invalid guest scope: {message}")
            } else {
                format!("Invalid guest scope ({path}): {message}")
            },
        )
    };
    let obj = match input {
        Value::Null => return Ok(GuestScope::default()),
        Value::Object(o) => o,
        _ => return bad("", "Expected object, received ".to_owned().as_str()),
    };
    let unknown: Vec<String> = obj
        .keys()
        .filter(|k| *k != "rooms" && *k != "folders")
        .map(|k| format!("'{k}'"))
        .collect();
    let list = |key: &str, max_len: Option<usize>| -> Result<Vec<String>, (String, String)> {
        let Some(v) = obj.get(key) else {
            return Ok(vec![]);
        };
        let Value::Array(items) = v else {
            return Err((key.to_owned(), "Expected array".to_owned()));
        };
        let mut out = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let Value::String(s) = item else {
                return Err((format!("{key}.{i}"), "Expected string".to_owned()));
            };
            if key == "rooms" && !is_room_id(s) {
                return Err((format!("{key}.{i}"), "a room id is a uuid".to_owned()));
            }
            if let Some(max) = max_len {
                let n = js::utf16_len(s);
                if n < 1 {
                    return Err((
                        format!("{key}.{i}"),
                        "String must contain at least 1 character(s)".to_owned(),
                    ));
                }
                if n > max {
                    return Err((
                        format!("{key}.{i}"),
                        format!("String must contain at most {max} character(s)"),
                    ));
                }
            }
            out.push(s.clone());
        }
        if items.len() > 100 {
            return Err((
                key.to_owned(),
                "Array must contain at most 100 element(s)".to_owned(),
            ));
        }
        Ok(out)
    };
    let rooms = match list("rooms", None) {
        Ok(r) => r,
        Err((path, message)) => return bad(&path, &message),
    };
    let raw_folders = match list("folders", Some(512)) {
        Ok(f) => f,
        Err((path, message)) => return bad(&path, &message),
    };
    if !unknown.is_empty() {
        return bad(
            "",
            &format!("Unrecognized key(s) in object: {}", unknown.join(", ")),
        );
    }
    let mut folders: Vec<String> = vec![];
    for raw in &raw_folders {
        let Some(folder) = normalize_folder(raw) else {
            return refuse(
                "invalid_input",
                format!("Invalid guest scope folder: {}", js::stringify(&json!(raw))),
            );
        };
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    let mut seen: Vec<String> = vec![];
    for r in rooms {
        let r = r.to_lowercase();
        if !seen.contains(&r) {
            seen.push(r);
        }
    }
    Ok(GuestScope {
        rooms: seen,
        folders,
    })
}

/// `storedGuestScope`: a guest's stored scope, the empty one when malformed;
/// `None` for every other role.
pub(crate) fn stored_guest_scope(role: &str, stored: Option<&Value>) -> Option<GuestScope> {
    if role != "guest" {
        return None;
    }
    match parse_guest_scope(stored.unwrap_or(&Value::Null)) {
        Ok(scope) => Some(scope),
        Err(_) => {
            tracing::error!("Stored guest scope is malformed; treating it as the empty scope");
            Some(GuestScope::default())
        }
    }
}

// ── the service context ──────────────────────────────────────────────────

/// What a space operation reads besides the database: the settings snapshot.
pub(crate) struct Sp<'a> {
    pub(crate) state: &'a AppState,
    pub(crate) db: &'a PgPool,
    settings: Arc<crate::pipeline::settings::Settings>,
}

impl<'a> Sp<'a> {
    pub(crate) async fn new(state: &'a AppState) -> Out<Self> {
        let native = state
            .native
            .as_ref()
            .ok_or_else(|| Failure::internal("native route without a database"))?;
        let settings = native
            .settings()
            .current()
            .await
            .ok_or_else(|| Failure::internal("no settings snapshot"))?;
        Ok(Self {
            state,
            db: &native.db,
            settings,
        })
    }

    pub(crate) fn settings(&self) -> &crate::pipeline::settings::Settings {
        &self.settings
    }

    pub(crate) fn setting(&self, key: &str) -> Option<&Value> {
        self.settings().service.get(key)
    }

    /// A numeric `spaces.*` setting.
    pub(crate) fn number(&self, key: &str, default: f64) -> f64 {
        self.setting(key).and_then(Value::as_f64).unwrap_or(default)
    }

    /// `federationHosts()`.
    pub(crate) fn hosts(&self) -> bool {
        matches!(
            self.setting("federation.mode").and_then(Value::as_str),
            Some("host" | "both")
        )
    }

    /// `publicLinkBase()`.
    pub(crate) fn public_link_base(&self) -> String {
        let raw = self
            .setting("oauth.publicUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.state
                    .native
                    .as_ref()
                    .and_then(|n| n.settings().env().get("PUBLIC_URL").cloned())
            })
            .unwrap_or_default();
        raw.strip_suffix('/').map_or(raw.clone(), str::to_owned)
    }

    pub(crate) fn gateway(&self) -> Option<&Arc<crate::gateway::Gateway>> {
        self.state.gateway()
    }
}

/// `Date.toISOString()` of a timestamptz column, in SQL.
pub(crate) fn iso(col: &str) -> String {
    format!("to_char({col} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')")
}

/// A `jsonb` (or `json`) column read as `::text`: this crate builds sqlx
/// without its JSON types.
#[derive(Clone, Debug, Default)]
pub(crate) struct Jsonb(pub(crate) Value);

impl std::ops::Deref for Jsonb {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.0
    }
}

impl sqlx::Type<sqlx::Postgres> for Jsonb {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <String as sqlx::Type<sqlx::Postgres>>::type_info()
    }
    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <String as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}

impl<'r> sqlx::Decode<'r, sqlx::Postgres> for Jsonb {
    fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
        let text = <&str as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
        Ok(Self(serde_json::from_str(text)?))
    }
}

// ── membership (getMembership) ───────────────────────────────────────────

/// `SpaceMembership`.
#[derive(Clone, Debug)]
pub(crate) struct Membership {
    pub(crate) role: String,
    pub(crate) scope: Option<GuestScope>,
    /// The install a member of another install acts through.
    pub(crate) remote: Option<String>,
}

/// How [`membership`] reads the row.
#[derive(Clone, Copy, Default)]
pub(crate) struct Read {
    /// `FOR SHARE` / `FOR UPDATE` of the membership row (in a transaction).
    pub(crate) lock: Option<&'static str>,
    /// Whatever the account's state (an owner managing that row).
    pub(crate) any_account: bool,
}

/// `getMembership`: the only read of `workspace_members`.
pub(crate) async fn membership(
    c: &mut PgConnection,
    hosts: bool,
    user_id: &str,
    workspace_id: &str,
    read: Read,
) -> Out<Option<Membership>> {
    if !is_uuid(user_id) || !is_uuid(workspace_id) {
        return Ok(None);
    }
    let may_act = if read.any_account {
        ""
    } else if hosts {
        " AND u.is_active AND (u.kind = 'local' OR (u.kind = 'remote' AND f.status = 'active'))"
    } else {
        " AND u.is_active AND u.kind = 'local'"
    };
    let lock = read
        .lock
        .map(|l| format!(" FOR {l} OF m"))
        .unwrap_or_default();
    let row: Option<(String, Option<Jsonb>, String, Option<String>)> =
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT m.role, m.scope::text, u.kind, u.remote_instance_id
             FROM workspace_members m
             JOIN workspaces w ON w.id = m.workspace_id
             JOIN users u ON u.id = m.user_id
             LEFT JOIN federation_instances f ON f.instance_id = u.remote_instance_id
             WHERE m.workspace_id = $2::uuid AND m.user_id = $1::uuid AND w.kind = 'shared'{may_act}
             LIMIT 1{lock}"
        )))
        .bind(user_id)
        .bind(workspace_id)
        .fetch_optional(&mut *c)
        .await?;
    Ok(row.map(|(role, scope, kind, remote)| Membership {
        scope: stored_guest_scope(&role, scope.as_deref()),
        role,
        remote: if kind == "remote" { remote } else { None },
    }))
}

/// [`membership`] on a pooled connection.
pub(crate) async fn membership_of(
    sp: &Sp<'_>,
    user_id: &str,
    workspace_id: &str,
) -> Out<Option<Membership>> {
    let mut c = sp.db.acquire().await?;
    membership(&mut c, sp.hosts(), user_id, workspace_id, Read::default()).await
}

/// `isSpaceArchived`: `not_found` for an id that names no space.
pub(crate) async fn is_archived(c: &mut PgConnection, workspace_id: &str) -> Out<bool> {
    if !is_uuid(workspace_id) {
        return refuse("not_found", "Space not found");
    }
    let row: Option<(bool,)> = sqlx::query_as(
        "SELECT archived_at IS NOT NULL FROM workspaces WHERE id = $1::uuid AND kind = 'shared' LIMIT 1",
    )
    .bind(workspace_id)
    .fetch_optional(&mut *c)
    .await?;
    match row {
        Some((archived,)) => Ok(archived),
        None => refuse("not_found", "Space not found"),
    }
}

/// `requireMember` (routes): `action` allowed, and the space open unless
/// reading.
pub(crate) async fn require_member(
    sp: &Sp<'_>,
    user: &str,
    ws: &str,
    action: &str,
) -> Out<Membership> {
    let m = require_can(membership_of(sp, user, ws).await?, action)?;
    if action != "read" {
        let mut c = sp.db.acquire().await?;
        if is_archived(&mut c, ws).await? {
            return refuse("archived", "This space is archived");
        }
    }
    Ok(m)
}

/// `writeSpaceAudit`.
pub(crate) async fn audit(
    c: &mut PgConnection,
    actor: &str,
    action: &str,
    workspace_id: &str,
    resource: Option<(&str, &str)>,
    details: Value,
) -> Out<()> {
    let (resource_type, resource_id) = resource.unwrap_or(("space", workspace_id));
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, workspace_id, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, $3::uuid, $4, $5, $6::jsonb)",
    )
    .bind(actor)
    .bind(action)
    .bind(workspace_id)
    .bind(resource_type)
    .bind(resource_id)
    .bind(details.to_string())
    .execute(&mut *c)
    .await?;
    Ok(())
}

// ── spaces ───────────────────────────────────────────────────────────────

/// One `workspaces` row of a space, as `summarize` reads it.
struct Space {
    id: String,
    name: String,
    slug: String,
    archived_at: Option<String>,
    created_by: Option<String>,
    created_at: String,
    funding: String,
    sponsor_user_id: Option<String>,
    sponsor_models: Value,
    agent_edit_mode: String,
}

type SpaceRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Jsonb,
    String,
);

fn space_cols() -> String {
    format!(
        "w.id::text, w.name, w.slug, {}, w.created_by::text, {}, w.agent_funding,
         w.sponsor_user_id::text, w.sponsor_models::text, w.agent_edit_mode",
        iso("w.archived_at"),
        iso("w.created_at")
    )
}

impl From<SpaceRow> for Space {
    fn from(r: SpaceRow) -> Self {
        Self {
            id: r.0,
            name: r.1,
            slug: r.2,
            archived_at: r.3,
            created_by: r.4,
            created_at: r.5,
            funding: r.6,
            sponsor_user_id: r.7,
            sponsor_models: r.8.0,
            agent_edit_mode: r.9,
        }
    }
}

/// `loadSpace`.
async fn load_space(
    c: &mut PgConnection,
    workspace_id: &str,
    for_update: bool,
) -> Out<Option<Space>> {
    if !is_uuid(workspace_id) {
        return Ok(None);
    }
    let lock = if for_update { " FOR UPDATE" } else { "" };
    let row: Option<SpaceRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {} FROM workspaces w WHERE w.id = $1::uuid AND w.kind = 'shared' LIMIT 1{lock}",
        space_cols()
    )))
    .bind(workspace_id)
    .fetch_optional(&mut *c)
    .await?;
    Ok(row.map(Space::from))
}

/// `summarize`.
fn summarize(s: &Space, role: &str, members: i64) -> Value {
    json!({
        "id": s.id,
        "name": s.name,
        "slug": s.slug,
        "role": role,
        "memberCount": members,
        "archivedAt": s.archived_at,
        "createdBy": s.created_by,
        "createdAt": s.created_at,
        "funding": s.funding,
        "sponsorUserId": s.sponsor_user_id,
        "sponsorModels": if s.sponsor_models.is_array() { s.sponsor_models.clone() } else { json!([]) },
        "agentEditMode": s.agent_edit_mode,
    })
}

async fn member_count(c: &mut PgConnection, workspace_id: &str) -> Out<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM workspace_members WHERE workspace_id = $1::uuid")
            .bind(workspace_id)
            .fetch_one(&mut *c)
            .await?,
    )
}

/// `authorize`: the actor's membership with `action` (locked `FOR SHARE` in
/// a transaction) and the space row.
async fn authorize(
    c: &mut PgConnection,
    sp: &Sp<'_>,
    actor: &str,
    ws: &str,
    action: &str,
    in_tx: bool,
) -> Out<(Membership, Space)> {
    let read = Read {
        lock: in_tx.then_some("SHARE"),
        any_account: false,
    };
    let m = require_can(membership(c, sp.hosts(), actor, ws, read).await?, action)?;
    match load_space(c, ws, false).await? {
        Some(space) => Ok((m, space)),
        None => refuse("not_found", "Space not found"),
    }
}

/// `membersVisibleToGuest`.
pub(crate) async fn members_visible_to_guest(
    c: &mut PgConnection,
    ws: &str,
    guest: &str,
    scope: &GuestScope,
) -> Out<Vec<String>> {
    let mut visible = vec![guest.to_owned()];
    if scope.rooms.is_empty() {
        return Ok(visible);
    }
    let rooms: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, room_visibility FROM sessions
         WHERE id::text = ANY($1) AND workspace_id = $2::uuid AND kind = 'room'",
    )
    .bind(&scope.rooms)
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    let members: Vec<(String, String)> = sqlx::query_as(
        "SELECT user_id::text, role FROM workspace_members WHERE workspace_id = $1::uuid",
    )
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    let non_guests: Vec<&String> = members
        .iter()
        .filter(|(_, r)| r != "guest")
        .map(|(u, _)| u)
        .collect();
    let mut add = |id: &str| {
        if !visible.iter().any(|v| v == id) {
            visible.push(id.to_owned());
        }
    };
    if rooms.iter().any(|(_, v)| v.as_deref() != Some("private")) {
        for id in &non_guests {
            add(id);
        }
    }
    let private: Vec<String> = rooms
        .iter()
        .filter(|(_, v)| v.as_deref() == Some("private"))
        .map(|(id, _)| id.clone())
        .collect();
    if !private.is_empty() {
        let inside: Vec<String> = sqlx::query_scalar(
            "SELECT user_id::text FROM room_members WHERE session_id::text = ANY($1)",
        )
        .bind(&private)
        .fetch_all(&mut *c)
        .await?;
        for id in inside.iter().filter(|id| non_guests.contains(id)) {
            add(id);
        }
    }
    let ids: Vec<String> = rooms.into_iter().map(|(id, _)| id).collect();
    for id in guests_in_rooms(c, ws, &ids).await? {
        add(&id);
    }
    Ok(visible)
}

/// `guestsInRooms`: the guests whose scope names one of `rooms`.
pub(crate) async fn guests_in_rooms(
    c: &mut PgConnection,
    ws: &str,
    rooms: &[String],
) -> Out<Vec<String>> {
    if rooms.is_empty() || !is_uuid(ws) {
        return Ok(vec![]);
    }
    let guests: Vec<(String, Option<Jsonb>)> = sqlx::query_as(
        "SELECT user_id::text, scope::text FROM workspace_members WHERE workspace_id = $1::uuid AND role = 'guest'",
    )
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    Ok(guests
        .into_iter()
        .filter(|(_, scope)| {
            stored_guest_scope("guest", scope.as_deref())
                .is_some_and(|s| s.rooms.iter().any(|r| rooms.contains(r)))
        })
        .map(|(u, _)| u)
        .collect())
}

/// `summarizeForGuest`.
async fn summarize_for_guest(
    c: &mut PgConnection,
    s: &Space,
    guest: &str,
    scope: &GuestScope,
) -> Out<Value> {
    let visible = members_visible_to_guest(c, &s.id, guest, scope).await?;
    let mut v = summarize(s, "guest", i64::try_from(visible.len()).unwrap_or(i64::MAX));
    let shown = |id: &Option<String>| match id {
        Some(id) if visible.contains(id) => json!(id),
        _ => Value::Null,
    };
    v["createdBy"] = shown(&s.created_by);
    v["sponsorUserId"] = shown(&s.sponsor_user_id);
    v["sponsorModels"] = json!([]);
    Ok(v)
}

/// `GET /api/spaces`: `listSpaces`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let mut c = sp.db.acquire().await?;
            let rows: Vec<(String, Option<Jsonb>, i64, SpaceRow)> = {
                let raw: Vec<(
                    String,
                    Option<Jsonb>,
                    i64,
                    String,
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    String,
                    String,
                    Option<String>,
                    Jsonb,
                    String,
                )> = sqlx::query_as(AssertSqlSafe(format!(
                    "SELECT m.role, m.scope::text,
                       (SELECT count(*) FROM workspace_members x WHERE x.workspace_id = w.id),
                       {}
                     FROM workspace_members m JOIN workspaces w ON w.id = m.workspace_id
                     WHERE m.user_id = $1::uuid AND w.kind = 'shared'
                     ORDER BY w.created_at DESC",
                    space_cols()
                )))
                .bind(&actor)
                .fetch_all(&mut *c)
                .await?;
                raw.into_iter()
                    .map(|r| {
                        (
                            r.0,
                            r.1,
                            r.2,
                            (r.3, r.4, r.5, r.6, r.7, r.8, r.9, r.10, r.11, r.12),
                        )
                    })
                    .collect()
            };
            let mut spaces = vec![];
            for (role, scope, members, row) in rows {
                let space = Space::from(row);
                spaces.push(match stored_guest_scope(&role, scope.as_deref()) {
                    Some(scope) => summarize_for_guest(&mut c, &space, &actor, &scope).await?,
                    None => summarize(&space, &role, members),
                });
            }
            Ok(Reply::ok(json!({ "spaces": spaces })))
        }
        .await,
    )
}

/// `POST /api/spaces`: `createSpace`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["name"])?;
        let name = string(&b, "name", (1, 120), true)?.unwrap_or_default();
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let name = checked_name(name, "Name must be 1–120 characters")?;
        let user: Option<(bool, bool)> =
            sqlx::query_as("SELECT is_admin, is_active FROM users WHERE id = $1::uuid LIMIT 1")
                .bind(&actor)
                .fetch_optional(sp.db)
                .await?;
        let Some((is_admin, true)) = user else {
            return refuse("not_found", "User not found");
        };
        if sp.setting("spaces.creation").and_then(Value::as_str) == Some("admins") && !is_admin {
            return refuse("forbidden_role", "Only admins may create spaces on this install");
        }
        let token = generate_token::<6>().map_err(|e| Failure::internal(e.to_string()))?;
        let mut tx = sp.db.begin().await?;
        let id: String = sqlx::query_scalar(
            "INSERT INTO workspaces (id, kind, user_id, created_by, slug, name, is_default, files_dir)
             SELECT g.id, 'shared', NULL, $1::uuid, $2, $3, false, g.id::text
             FROM (SELECT gen_random_uuid() AS id) g RETURNING id::text",
        )
        .bind(&actor)
        .bind(format!("space-{token}"))
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'owner')",
        )
        .bind(&id)
        .bind(&actor)
        .execute(&mut *tx)
        .await?;
        super::rooms::create_room_in_tx(&mut tx, &id, &actor, super::rooms::DEFAULT_ROOM_TITLE, "space", &[])
            .await?;
        audit(&mut tx, &actor, "space_created", &id, None, json!({ "name": name })).await?;
        let space = load_space(&mut tx, &id, false)
            .await?
            .ok_or_else(|| Failure::internal("space vanished"))?;
        tx.commit().await?;
        tracing::info!(workspace_id = id, by = actor, "Space created");
        Ok(Reply::status(StatusCode::CREATED, summarize(&space, "owner", 1)))
    }
    .await)
}

/// `assertName` (and `assertTitle` of rooms): the trimmed text or `invalid_name`.
pub(crate) fn checked_name<'a>(name: &'a str, message: &str) -> Out<&'a str> {
    let trimmed = js_trim(name);
    let n = js::utf16_len(trimmed);
    if n == 0 || n > 120 {
        return refuse("invalid_name", message);
    }
    Ok(trimmed)
}

/// `GET /api/spaces/{id}`: `getSpace`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let mut c = sp.db.acquire().await?;
            let (m, space) = authorize(&mut c, &sp, &actor, &id, "read", false).await?;
            if let Some(scope) = &m.scope {
                return Ok(Reply::ok(
                    summarize_for_guest(&mut c, &space, &actor, scope).await?,
                ));
            }
            let n = member_count(&mut c, &id).await?;
            Ok(Reply::ok(summarize(&space, &m.role, n)))
        }
        .await,
    )
}

/// The shared body of rename, agent edit mode, archive and unarchive: one
/// `workspaces` update and its audit row under `manage_space`.
async fn update_space(
    sp: &Sp<'_>,
    actor: &str,
    ws: &str,
    change: impl FnOnce(&Space) -> Out<Option<(String, Value, &'static str)>>,
) -> Out<(Value, bool)> {
    let mut tx = sp.db.begin().await?;
    let (m, space) = authorize(&mut tx, sp, actor, ws, "manage_space", true).await?;
    let Some((set, details, action)) = change(&space)? else {
        let n = member_count(&mut tx, ws).await?;
        tx.commit().await?;
        return Ok((summarize(&space, &m.role, n), false));
    };
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE workspaces SET {set}, updated_at = now() WHERE id = $1::uuid"
    )))
    .bind(ws)
    .execute(&mut *tx)
    .await?;
    audit(&mut tx, actor, action, ws, None, details).await?;
    let updated = load_space(&mut tx, ws, false)
        .await?
        .ok_or_else(|| Failure::internal("space vanished"))?;
    let n = member_count(&mut tx, ws).await?;
    tx.commit().await?;
    Ok((summarize(&updated, &m.role, n), true))
}

/// `PATCH /api/spaces/{id}`: `renameSpace`.
pub(crate) async fn rename(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["name"])?;
            let name = string(&b, "name", (1, 120), true)?.unwrap_or_default();
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let name = checked_name(name, "Name must be 1–120 characters")?.to_owned();
            let (summary, _) = update_space(&sp, &actor, &id, |space| {
                if space.archived_at.is_some() {
                    return refuse("archived", "This space is archived");
                }
                Ok(Some((
                    format!("name = {}", sql_text(&name)),
                    json!({ "previousValue": space.name, "newValue": name }),
                    "space_updated",
                )))
            })
            .await?;
            Ok(Reply::ok(summary))
        }
        .await,
    )
}

/// A SQL string literal (`'…'` with quotes doubled); the values here are
/// validated names and fixed words.
fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `PUT /api/spaces/{id}/agent-edit-mode`: `setAgentEditMode`.
pub(crate) async fn agent_edit_mode(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["mode"])?;
        let mode = literal(&b, "mode", &["suggest", "direct"], true)?
            .unwrap_or_default()
            .to_owned();
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let (summary, _) = update_space(&sp, &actor, &id, |space| {
            if space.archived_at.is_some() {
                return refuse("archived", "This space is archived");
            }
            Ok(Some((
                format!("agent_edit_mode = {}", sql_text(&mode)),
                json!({ "field": "agentEditMode", "previousValue": space.agent_edit_mode, "newValue": mode }),
                "space_updated",
            )))
        })
        .await?;
        Ok(Reply::ok(summary))
    }
    .await)
}

/// `POST /api/spaces/{id}/archive`: `archiveSpace`, then `freezeSpace`'s
/// database step (queued jobs).
pub(crate) async fn archive(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let (mut summary, changed) = update_space(&sp, &actor, &id, |space| {
                Ok(space.archived_at.is_none().then(|| {
                    (
                        "archived_at = now()".to_owned(),
                        json!({ "archived": true }),
                        "space_archived",
                    )
                }))
            })
            .await?;
            if changed
                && let Some(warning) =
                    follow_up("Space archive", cancel_queued_jobs(sp.db, &id, None).await)
            {
                summary["warning"] = json!(warning);
            }
            if changed {
                if let Some(manager) = crate::agent_host::live_manager(sp.state) {
                    let _ = manager.stop_workspace(&id, None, None);
                }
                let changes = async {
                    let mut tx = sp.db.begin().await?;
                    let why = "This space was archived.";
                    crate::connection_changes::stop_open(&mut tx, "workspace_id", &id, why).await?;
                    Out::Ok(tx.commit().await?)
                };
                if let Some(warning) = follow_up("Stop proposed changes", changes.await) {
                    summary["warning"] = json!(warning);
                }
                let approvals = sp
                    .state
                    .approvals
                    .expire_scope(sp.state, None, Some(&id), "This space was archived.")
                    .await
                    .map_err(Refusal::Fail);
                if let Some(warning) = follow_up("Expire space approvals", approvals) {
                    summary["warning"] = json!(warning);
                }
                crate::collab_host::space_archived(sp.state, &id, true).await;
            }
            Ok(Reply::ok(summary))
        }
        .await,
    )
}

/// `POST /api/spaces/{id}/unarchive`: `unarchiveSpace`.
pub(crate) async fn unarchive(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let (summary, changed) = update_space(&sp, &actor, &id, |space| {
                Ok(space.archived_at.is_some().then(|| {
                    (
                        "archived_at = NULL".to_owned(),
                        json!({ "archived": false }),
                        "space_updated",
                    )
                }))
            })
            .await?;
            if changed {
                crate::collab_host::space_archived(sp.state, &id, false).await;
            }
            Ok(Reply::ok(summary))
        }
        .await,
    )
}

/// `DELETE /api/spaces/{id}`: purge an archived space after its retention period.
pub(crate) async fn purge(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let mut tx = sp.db.begin().await?;
            let read = Read {
                lock: Some("SHARE"),
                any_account: false,
            };
            require_can(
                membership(&mut tx, sp.hosts(), &actor, &id, read).await?,
                "manage_space",
            )?;
            let row: Option<(String, Option<f64>)> = sqlx::query_as(
                "SELECT id::text, extract(epoch FROM now() - archived_at)::float8 FROM workspaces
             WHERE id = $1::uuid AND kind = 'shared' FOR UPDATE",
            )
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((id, archived_for)) = row else {
                return refuse("not_found", "Space not found");
            };
            let Some(seconds) = archived_for else {
                return refuse("not_purgeable", "Archive the space before deleting it");
            };
            let days = sp.number("spaces.purgeAfterArchiveDays", 7.0);
            if seconds < days * 24.0 * 3600.0 {
                return refuse(
                    "not_purgeable",
                    format!(
                        "A space can be deleted {} day(s) after it was archived",
                        js::number_to_string(days)
                    ),
                );
            }
            Ok(Reply::ok(space_purge::run(&sp, tx, &actor, &id).await?))
        }
        .await,
    )
}

// ── members ──────────────────────────────────────────────────────────────

/// `GET /api/spaces/{id}/members`: `listMembers`.
pub(crate) async fn members(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let mut c = sp.db.acquire().await?;
        let (m, _) = authorize(&mut c, &sp, &actor, &id, "read", false).await?;
        let visible = match (&m.role[..], &m.scope) {
            ("guest", Some(scope)) => {
                Some(members_visible_to_guest(&mut c, &id, &actor, scope).await?)
            }
            _ => None,
        };
        let rows: Vec<(String, String, String, String, Option<Jsonb>, String, Option<String>)> =
            sqlx::query_as(AssertSqlSafe(format!(
                "SELECT m.user_id::text, u.username, m.role, {}, m.scope::text, u.kind, u.remote_instance_id
                 FROM workspace_members m JOIN users u ON u.id = m.user_id
                 WHERE m.workspace_id = $1::uuid AND ($2::text[] IS NULL OR m.user_id::text = ANY($2))
                 ORDER BY m.joined_at",
                iso("m.joined_at")
            )))
            .bind(&id)
            .bind(visible.as_ref())
            .fetch_all(&mut *c)
            .await?;
        let managing = can(Some(&m.role), "manage_members");
        let ids: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        let names = display_names(&mut c, &ids).await?;
        let members: Vec<Value> = rows
            .into_iter()
            .map(|(user_id, username, role, joined_at, scope, kind, instance)| {
                let mut v = json!({
                    "userId": user_id,
                    "username": username,
                    "role": role,
                    "joinedAt": joined_at,
                    "displayName": names.iter().find(|(id, _)| *id == user_id).map_or(username.clone(), |(_, n)| n.clone()),
                    "remote": kind == "remote",
                });
                if kind == "remote"
                    && let Some(instance) = instance
                {
                    v["instanceId"] = json!(instance);
                }
                if managing && let Some(scope) = stored_guest_scope(&role, scope.as_deref()) {
                    v["scope"] = scope.to_json();
                }
                v
            })
            .collect();
        Ok(Reply::ok(json!({ "members": members })))
    }
    .await)
}

/// `userLabels`: `(id, name, agent name)`. The username; a member of another
/// install with its instance badge (`remoteMemberLabel`,
/// `anna [B:abcd1234efgh]`) and the label of its own agent's posts
/// (`remoteAgentLabel`).
pub(crate) async fn user_labels(
    c: &mut PgConnection,
    ids: &[String],
) -> Out<Vec<(String, String, Option<String>)>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, username, kind, remote_instance_id FROM users WHERE id::text = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut *c)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, username, kind, instance)| match (kind.as_str(), instance) {
                ("remote", Some(i)) => {
                    let handle = username.strip_prefix('~').unwrap_or(&username);
                    let name = match handle.rfind('@') {
                        Some(at) if at > 0 => &handle[..at],
                        _ => handle,
                    };
                    let badge = format!("[B:{}]", i.chars().take(12).collect::<String>());
                    (
                        id,
                        format!("{name} {badge}"),
                        Some(format!("{name}'s agent {badge}")),
                    )
                }
                _ => (id, username, None),
            },
        )
        .collect())
}

/// `displayNames`.
pub(crate) async fn display_names(
    c: &mut PgConnection,
    ids: &[String],
) -> Out<Vec<(String, String)>> {
    Ok(user_labels(c, ids)
        .await?
        .into_iter()
        .map(|(id, name, _)| (id, name))
        .collect())
}

/// `assertNotLastOwner`: locks the owner rows.
async fn assert_not_last_owner(c: &mut PgConnection, ws: &str, user: &str) -> Out<()> {
    let owners: Vec<String> = sqlx::query_scalar(
        "SELECT user_id::text FROM workspace_members WHERE workspace_id = $1::uuid AND role = 'owner' FOR UPDATE",
    )
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    if owners.len() == 1 && owners[0] == user {
        return refuse(
            "last_owner",
            "The last owner of a space cannot be removed, demoted or leave; make another member an owner first",
        );
    }
    Ok(())
}

/// `revokeInvitesBy`: the open invites `creator` made, one audit row each.
async fn revoke_invites_by(c: &mut PgConnection, actor: &str, ws: &str, creator: &str) -> Out<()> {
    let ids: Vec<String> = sqlx::query_scalar(
        "UPDATE workspace_invites SET revoked_at = now()
         WHERE workspace_id = $1::uuid AND created_by = $2::uuid AND revoked_at IS NULL RETURNING id::text",
    )
    .bind(ws)
    .bind(creator)
    .fetch_all(&mut *c)
    .await?;
    for id in ids {
        audit(
            c,
            actor,
            "space_invite_revoked",
            ws,
            Some(("space_invite", &id)),
            json!({ "reason": "creator_lost_access", "createdBy": creator }),
        )
        .await?;
    }
    Ok(())
}

/// `clearLostSponsorInTx`: the sponsor is no longer an owner.
async fn clear_lost_sponsor(
    c: &mut PgConnection,
    actor: &str,
    ws: &str,
    user: &str,
    new_role: Option<&str>,
) -> Out<bool> {
    if new_role == Some("owner") {
        return Ok(false);
    }
    let cleared: Vec<String> = sqlx::query_scalar(
        "UPDATE workspaces SET sponsor_user_id = NULL, sponsor_models = '[]'::jsonb, updated_at = now()
         WHERE id = $1::uuid AND sponsor_user_id = $2::uuid RETURNING id::text",
    )
    .bind(ws)
    .bind(user)
    .fetch_all(&mut *c)
    .await?;
    if cleared.is_empty() {
        return Ok(false);
    }
    let reason = if new_role.is_some() {
        "sponsor_downgraded"
    } else {
        "sponsor_removed"
    };
    audit(
        c,
        actor,
        "space_updated",
        ws,
        None,
        json!({ "field": "funding", "reason": reason, "changes": { "sponsor": { "previousValue": user, "newValue": null } } }),
    )
    .await?;
    Ok(true)
}

/// `PATCH /api/spaces/{id}/members/{userId}`: `setRole`.
pub(crate) async fn set_role(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, target)): Path<(String, String)>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["role", "scope"])?;
            let role = literal(
                &b,
                "role",
                &["owner", "editor", "commenter", "viewer", "guest"],
                true,
            )?
            .unwrap_or_default()
            .to_owned();
            let scope_in = match b.get("scope") {
                None => None,
                Some(v @ Value::Object(o))
                    if o.keys().all(|k| k == "rooms" || k == "folders")
                        && o.values().all(|x| {
                            x.as_array().is_some_and(|a| a.iter().all(Value::is_string))
                        }) =>
                {
                    Some(v.clone())
                }
                Some(_) => return Err(invalid()),
            };
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            if scope_in.is_some() && role != "guest" {
                return refuse("invalid_input", "Only a guest has a scope");
            }
            let mut tx = sp.db.begin().await?;
            authorize(&mut tx, &sp, &actor, &id, "manage_members", true).await?;
            let read = Read {
                lock: Some("UPDATE"),
                any_account: true,
            };
            let Some(t) = membership(&mut tx, sp.hosts(), &target, &id, read).await? else {
                return refuse("not_found", "Member not found");
            };
            if role == "owner" && t.remote.is_some() {
                return refuse(
                    "forbidden_role",
                    "A member from another install cannot be an owner of this space",
                );
            }
            let scope = if role != "guest" {
                None
            } else if let Some(input) = &scope_in {
                Some(guest_scope_for_write(&mut tx, &id, input).await?)
            } else {
                Some(t.scope.clone().unwrap_or_default())
            };
            if t.role == "owner" && role != "owner" {
                assert_not_last_owner(&mut tx, &id, &target).await?;
            }
            let updated: Option<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
                "UPDATE workspace_members SET role = $3, scope = $4::jsonb
             WHERE workspace_id = $1::uuid AND user_id = $2::uuid RETURNING role, {}",
                iso("joined_at")
            )))
            .bind(&id)
            .bind(&target)
            .bind(&role)
            .bind(scope.as_ref().map(|s| s.to_json().to_string()))
            .fetch_optional(&mut *tx)
            .await?;
            let Some((new_role, joined_at)) = updated else {
                return refuse("not_found", "Member not found");
            };
            if can(Some(&t.role), "manage_invites") && !can(Some(&role), "manage_invites") {
                revoke_invites_by(&mut tx, &actor, &id, &target).await?;
            }
            let sponsor_lost =
                clear_lost_sponsor(&mut tx, &actor, &id, &target, Some(&role)).await?;
            let scope_changed = t.scope.as_ref().map(GuestScope::to_json)
                != scope.as_ref().map(GuestScope::to_json);
            if t.role != role || scope_changed {
                let mut details = json!({ "previousValue": t.role, "newValue": role });
                if scope_changed {
                    details["scopeChanged"] = json!(true);
                }
                audit(
                    &mut tx,
                    &actor,
                    "space_member_role_changed",
                    &id,
                    Some(("space_member", &target)),
                    details,
                )
                .await?;
            }
            let username: Option<String> =
                sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid LIMIT 1")
                    .bind(&target)
                    .fetch_optional(&mut *tx)
                    .await?;
            tx.commit().await?;
            let mut view = json!({
                "userId": target,
                "username": username.unwrap_or_default(),
                "role": new_role,
                "joinedAt": joined_at,
            });
            let revoked = loses_grant(&t.role, &role) || (role == "guest" && scope_changed);
            let granted = t.role != role && !loses_grant(&t.role, &role);
            let mut warnings = vec![];
            if revoked || granted {
                warnings
                    .extend(after_membership_change(&sp, &id, &target, "Space role change").await);
            }
            if sponsor_lost {
                warnings.extend(pause_sponsored(&id));
            }
            if !warnings.is_empty() {
                view["warning"] = json!(warnings.join("; "));
            }
            Ok(Reply::ok(view))
        }
        .await,
    )
}

/// `guestScopeForWrite`: shape, then rooms of this space (`assertGuestRooms`).
pub(crate) async fn guest_scope_for_write(
    c: &mut PgConnection,
    ws: &str,
    input: &Value,
) -> Out<GuestScope> {
    let scope = parse_guest_scope(input)?;
    if scope.rooms.is_empty() {
        return Ok(scope);
    }
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM sessions WHERE id::text = ANY($1) AND workspace_id = $2::uuid AND kind = 'room'",
    )
    .bind(&scope.rooms)
    .bind(ws)
    .fetch_all(&mut *c)
    .await?;
    if let Some(missing) = scope.rooms.iter().find(|r| !found.contains(r)) {
        return refuse(
            "invalid_input",
            format!("Invalid guest scope: {missing} is not a room of this space"),
        );
    }
    Ok(scope)
}

/// `DELETE /api/spaces/{id}/members/{userId}`: `removeMember` (or
/// `leaveSpace` for oneself).
pub(crate) async fn remove_member(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, target)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let leaving = target == actor;
            let mut tx = sp.db.begin().await?;
            let previous = if leaving {
                let read = Read {
                    lock: Some("UPDATE"),
                    any_account: false,
                };
                let Some(m) = membership(&mut tx, sp.hosts(), &actor, &id, read).await? else {
                    return refuse("not_found", "Space not found");
                };
                m.role
            } else {
                authorize(&mut tx, &sp, &actor, &id, "manage_members", true).await?;
                let read = Read {
                    lock: Some("UPDATE"),
                    any_account: true,
                };
                let Some(t) = membership(&mut tx, sp.hosts(), &target, &id, read).await? else {
                    return refuse("not_found", "Member not found");
                };
                t.role
            };
            if previous == "owner" {
                assert_not_last_owner(&mut tx, &id, &target).await?;
            }
            remove_membership_rows(&mut tx, &actor, &id, &target).await?;
            let mut details = json!({ "previousValue": previous });
            if leaving {
                details["left"] = json!(true);
            }
            audit(
                &mut tx,
                &actor,
                "space_member_removed",
                &id,
                Some(("space_member", &target)),
                details,
            )
            .await?;
            let sponsor_lost = clear_lost_sponsor(&mut tx, &actor, &id, &target, None).await?;
            tx.commit().await?;
            if !leaving {
                tracing::info!(
                    workspace_id = id,
                    user_id = target,
                    by = actor,
                    "Space member removed"
                );
            }
            let what = if leaving {
                "Leaving a space"
            } else {
                "Space member removal"
            };
            let mut warnings = after_membership_change(&sp, &id, &target, what).await;
            if sponsor_lost {
                warnings.extend(pause_sponsored(&id));
            }
            let mut body = json!({ "success": true });
            if !warnings.is_empty() {
                body["warning"] = json!(warnings.join("; "));
            }
            Ok(Reply::ok(body))
        }
        .await,
    )
}

// ── membership follow-ups (spaces/membership.ts) ─────────────────────────

async fn remove_membership_rows(
    tx: &mut PgConnection,
    actor: &str,
    id: &str,
    target: &str,
) -> Out<()> {
    sqlx::query(
        "DELETE FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(id)
    .bind(target)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM plugin_store WHERE user_id = $1::uuid AND workspace_id = $2::uuid")
        .bind(target)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    revoke_invites_by(tx, actor, id, target).await?;
    Ok(())
}

/// Remove a remote member after a verified peer leave or an administrator block.
pub(crate) async fn remove_remote_member(
    sp: &Sp<'_>,
    blocked_by: Option<&str>,
    instance: &str,
    id: &str,
    target: &str,
    handle: &str,
) -> Out<Vec<String>> {
    let mut tx = sp.db.begin().await?;
    let read = Read {
        lock: Some("UPDATE"),
        any_account: true,
    };
    let Some(member) = membership(&mut tx, sp.hosts(), target, id, read)
        .await?
        .filter(|m| m.remote.as_deref() == Some(instance))
    else {
        return refuse("not_found", "Space not found");
    };
    if member.role == "owner" {
        assert_not_last_owner(&mut tx, id, target).await?;
    }
    remove_membership_rows(&mut tx, target, id, target).await?;
    let mut details = json!({
        "previousValue":member.role,"left":blocked_by.is_none(),"instanceId":instance,"memberHandle":handle,
    });
    let (actor, action) = if let Some(admin) = blocked_by {
        details["instanceBlocked"] = json!(true);
        details["blockedBy"] = json!(admin);
        (admin, "space_member_removed")
    } else {
        (target, "space_left_remote")
    };
    audit(
        &mut tx,
        actor,
        action,
        id,
        Some(("space_member", target)),
        details,
    )
    .await?;
    let sponsor_lost = clear_lost_sponsor(&mut tx, target, id, target, None).await?;
    tx.commit().await?;
    let mut warnings = after_membership_change(sp, id, target, "Leaving a space").await;
    if sponsor_lost {
        warnings.extend(pause_sponsored(id));
    }
    Ok(warnings)
}

/// `settleFollowUp`: a failed step is logged and reported, the change stands.
fn follow_up(what: &str, result: Out<()>) -> Option<String> {
    match result {
        Ok(()) => None,
        Err(_) => {
            tracing::error!(what, "follow-up failed; the change itself is committed");
            Some(format!("{what}: follow-up failed"))
        }
    }
}

/// `cancelQueuedJobs`.
pub(crate) async fn cancel_queued_jobs(db: &PgPool, ws: &str, user: Option<&str>) -> Out<()> {
    sqlx::query(
        "UPDATE background_jobs SET status = 'cancelled', error = 'Space access changed before the job started',
           finished_at = now(), updated_at = now()
         WHERE workspace_id = $1::uuid AND status = 'queued' AND ($2::uuid IS NULL OR user_id = $2::uuid)",
    )
    .bind(ws)
    .bind(user)
    .execute(db)
    .await?;
    Ok(())
}

/// `syncDataSources`: pause or resume `user`'s data sources on the space's
/// artifacts as their write access goes or comes back.
pub(crate) async fn sync_data_sources(sp: &Sp<'_>, ws: &str, user: &str) -> Out<()> {
    let m = membership_of(sp, user, ws).await?;
    let may_write = can(m.as_ref().map(|m| m.role.as_str()), "write");
    let sql = if may_write {
        "UPDATE artifact_data_sources SET paused_at = NULL, paused_reason = NULL, updated_at = now()
         WHERE principal_id = $2 AND artifact_id IN (SELECT id FROM artifacts WHERE workspace_id = $1::uuid)
           AND paused_at IS NOT NULL AND paused_reason = 'membership'"
    } else {
        "UPDATE artifact_data_sources SET paused_at = now(), paused_reason = 'membership', updated_at = now()
         WHERE principal_id = $2 AND artifact_id IN (SELECT id FROM artifacts WHERE workspace_id = $1::uuid)
           AND paused_at IS NULL"
    };
    sqlx::query(sql).bind(ws).bind(user).execute(sp.db).await?;
    Ok(())
}

/// `onMembershipChanged` / `onMembershipGranted`, the steps this process can
/// take: queued jobs, data sources, file leases, the rooms' subscriptions and
/// presence on the Rust gateway. Returns the warnings of failed steps.
// ponytail: group-channel bindings and host revocation notices still need the native runtime.
async fn after_membership_change(sp: &Sp<'_>, ws: &str, user: &str, what: &str) -> Vec<String> {
    let mut failed = vec![];
    if sp
        .state
        .approvals
        .expire_scope(
            sp.state,
            Some(user),
            Some(ws),
            "Your access to this space changed.",
        )
        .await
        .is_err()
    {
        failed.push("expire approvals");
    }
    if cancel_queued_jobs(sp.db, ws, Some(user)).await.is_err() {
        failed.push("cancel queued jobs");
    }
    if sync_data_sources(sp, ws, user).await.is_err() {
        failed.push("pause data sources");
    }
    if super::channels::group_store::end_bindings_of_former_owner(sp.db, ws, user)
        .await
        .is_err()
    {
        failed.push("group channels");
    }
    let leases = async {
        let m = membership_of(sp, user, ws).await?;
        if !can(m.as_ref().map(|m| m.role.as_str()), "write") {
            let dropped = sqlx::query("DELETE FROM file_leases WHERE workspace_id = $1::uuid AND holder_user_id = $2::uuid")
                .bind(ws)
                .bind(user)
                .execute(sp.db)
                .await?
                .rows_affected();
            // `dropMemberLeases`: the space hears that its leases changed.
            if dropped > 0 {
                publish_leases(sp, ws).await?;
            }
        }
        Out::Ok(())
    };
    if leases.await.is_err() {
        failed.push("file leases");
    }
    if super::rooms::on_rooms_membership_changed(sp, ws, user)
        .await
        .is_err()
    {
        failed.push("rooms");
    }
    crate::collab_host::membership_changed(sp.state, ws, user).await;
    if failed.is_empty() {
        return vec![];
    }
    tracing::error!(
        workspace_id = ws,
        user_id = user,
        ?failed,
        "{what}: follow-up failed"
    );
    vec![format!("Membership change: {} failed", failed.join(", "))]
}

/// `pauseSponsoredWork` after the sponsor went.
// ponytail: sponsored agents run in Node until the cutover; nothing to stop here.
fn pause_sponsored(_ws: &str) -> Option<String> {
    None
}

// ── funding ──────────────────────────────────────────────────────────────

/// `LIABILITY`.
fn liability(mode: &str) -> u8 {
    match mode {
        "unattended" => 1,
        "sponsored" => 2,
        _ => 0,
    }
}

/// `PUT /api/spaces/{id}/funding`: `setSpaceFunding`.
pub(crate) async fn funding(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["mode", "sponsor", "sponsorModels"])?;
        let mode_in = literal(&b, "mode", &["own", "unattended", "sponsored"], false)?.map(str::to_owned);
        let sponsor_in = match b.get("sponsor") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) if s == "me" => Some(Some(())),
            Some(_) => return Err(invalid()),
        };
        let models_in = match b.get("sponsorModels") {
            None => None,
            Some(Value::Array(items)) if items.len() <= 20 => {
                let mut out = vec![];
                for item in items {
                    match item {
                        Value::String(s) if (1..=200).contains(&js::utf16_len(s)) => out.push(s.clone()),
                        _ => return Err(invalid()),
                    }
                }
                Some(out)
            }
            Some(_) => return Err(invalid()),
        };
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let models = models_in.map(|m| {
            let mut out: Vec<String> = vec![];
            for name in m.iter().map(|s| js_trim(s)).filter(|s| !s.is_empty()) {
                if !out.iter().any(|o| o == name) {
                    out.push(name.to_owned());
                }
            }
            out
        });
        if models.as_ref().is_some_and(|m| m.len() > 20) {
            return refuse("invalid_input", "At most 20 sponsor models");
        }
        if let Some(models) = &models {
            assert_own_models(sp.db, &actor, models).await?;
        }
        let mut tx = sp.db.begin().await?;
        let read = Read { lock: Some("SHARE"), any_account: false };
        require_can(membership(&mut tx, sp.hosts(), &actor, &id, read).await?, "manage_space")?;
        let Some(space) = load_space(&mut tx, &id, true).await? else {
            return refuse("not_found", "Space not found");
        };
        if space.archived_at.is_some() {
            return refuse("archived", "This space is archived");
        }
        let mode = mode_in.unwrap_or_else(|| space.funding.clone());
        let mut sponsor = space.sponsor_user_id.clone();
        match sponsor_in {
            Some(Some(())) => sponsor = Some(actor.clone()),
            Some(None) => sponsor = None,
            None => {}
        }
        let mut sponsor_models = if sponsor == space.sponsor_user_id {
            space.sponsor_models.clone()
        } else {
            json!([])
        };
        if let Some(models) = models {
            if sponsor.as_deref() != Some(actor.as_str()) {
                return refuse("forbidden_role", "Only the sponsor chooses the sponsor models");
            }
            sponsor_models = json!(models);
        }
        if sponsor.is_some() && liability(&mode) > liability(&space.funding) && sponsor.as_deref() != Some(actor.as_str()) {
            return refuse(
                "forbidden_role",
                "Only the sponsor can make the space pay for more: ask them, or clear the sponsor first",
            );
        }
        let mut changes = Map::new();
        if mode != space.funding {
            changes.insert("agentFunding".into(), json!({ "previousValue": space.funding, "newValue": mode }));
        }
        if sponsor != space.sponsor_user_id {
            changes.insert("sponsor".into(), json!({ "previousValue": space.sponsor_user_id, "newValue": sponsor }));
        }
        if js::stringify(&sponsor_models) != js::stringify(&space.sponsor_models) {
            changes.insert(
                "sponsorModels".into(),
                json!({ "previousValue": space.sponsor_models, "newValue": sponsor_models }),
            );
        }
        if !changes.is_empty() {
            sqlx::query(
                "UPDATE workspaces SET agent_funding = $2, sponsor_user_id = $3::uuid, sponsor_models = $4::jsonb,
                   updated_at = now() WHERE id = $1::uuid",
            )
            .bind(&id)
            .bind(&mode)
            .bind(sponsor.as_deref())
            .bind(sponsor_models.to_string())
            .execute(&mut *tx)
            .await?;
            audit(&mut tx, &actor, "space_updated", &id, None, json!({ "field": "funding", "changes": changes })).await?;
        }
        tx.commit().await?;
        Ok(Reply::ok(json!({ "mode": mode, "sponsorUserId": sponsor, "sponsorModels": sponsor_models })))
    }
    .await)
}

/// `assertOwnModels`: each name an enabled API model row of `user`'s own.
async fn assert_own_models(db: &PgPool, user: &str, names: &[String]) -> Out<()> {
    for name in names {
        // `getModel` answers an `ext/` name from the extension rows, which
        // have no owner: never one of the member's own.
        if octipus_models::registry::is_extension_model_name(name) {
            return refuse(
                "invalid_input",
                format!("\"{name}\" is not one of your own models"),
            );
        }
        let row: Option<(Option<String>, bool, String)> = sqlx::query_as(
            "SELECT owner_user_id::text, is_enabled, provider FROM model_config WHERE name = $1 AND is_enabled LIMIT 1",
        )
        .bind(name)
        .fetch_optional(db)
        .await?;
        match row {
            Some((Some(owner), true, provider)) if owner == user => {
                if provider == "cli" {
                    return refuse(
                        "invalid_input",
                        format!(
                            "\"{name}\" is a CLI subscription: its credential would reach the members' agents, so it cannot be a sponsor model"
                        ),
                    );
                }
            }
            _ => {
                return refuse(
                    "invalid_input",
                    format!("\"{name}\" is not one of your own models"),
                );
            }
        }
    }
    Ok(())
}

// ── budgets (spend-budgets.ts, space part) ───────────────────────────────

/// `GET /api/spaces/{id}/budget`.
pub(crate) async fn budget(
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
                return refuse("forbidden_role", "Guests do not see the space's budgets");
            }
            Ok(Reply::ok(
                json!({ "budgets": space_budget_statuses(sp.db, &id, &actor).await? }),
            ))
        }
        .await,
    )
}

/// `PUT /api/spaces/{id}/budget`: `setSpaceBudget` and its audit row.
pub(crate) async fn set_budget(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["kind", "period", "limitUsd", "warnRatio"])?;
        let kind = literal(&b, "kind", &["space", "space_member"], true)?.unwrap_or_default().to_owned();
        let period = literal(&b, "period", &["day", "month"], true)?.unwrap_or_default().to_owned();
        let limit = match b.get("limitUsd") {
            Some(Value::Null) => None,
            Some(Value::Number(n)) => n.as_f64(),
            _ => return Err(invalid()),
        };
        let warn = match b.get("warnRatio") {
            None => None,
            Some(Value::Number(n)) => n.as_f64(),
            Some(_) => return Err(invalid()),
        };
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        require_member(&sp, &actor, &id, "manage_space").await?;
        if limit.is_some_and(|l| l.is_nan() || l <= 0.0) {
            return refuse("invalid_input", "limitUsd must be a positive number or null");
        }
        if warn.is_some_and(|w| w.is_nan() || w <= 0.0 || w > 1.0) {
            return refuse("invalid_input", "warnRatio must be in (0, 1]");
        }
        let scope_ref = id.to_lowercase();
        let mut tx = sp.db.begin().await?;
        let existing: Option<(String, String, String)> = sqlx::query_as(
            "SELECT id::text, limit_usd::text, warn_ratio::text FROM spend_budgets
             WHERE scope_kind = $1 AND scope_ref = $2 AND period = $3 LIMIT 1",
        )
        .bind(&kind)
        .bind(&scope_ref)
        .bind(&period)
        .fetch_optional(&mut *tx)
        .await?;
        let previous = existing
            .as_ref()
            .map(|(_, l, w)| (l.parse::<f64>().unwrap_or(f64::NAN), w.parse::<f64>().unwrap_or(f64::NAN)));
        let (budget_id, changed) = match limit {
            None => {
                let gone: Vec<String> = sqlx::query_scalar(
                    "DELETE FROM spend_budgets WHERE scope_kind = $1 AND scope_ref = $2 AND period = $3 RETURNING id::text",
                )
                .bind(&kind)
                .bind(&scope_ref)
                .bind(&period)
                .fetch_all(&mut *tx)
                .await?;
                (None, !gone.is_empty())
            }
            Some(l) if previous.is_some_and(|(pl, pw)| pl == l && warn.is_none_or(|w| w == pw)) => {
                (existing.as_ref().map(|e| e.0.clone()), false)
            }
            Some(l) => {
                // `warnRatio` keeps its stored (or default) value when not given.
                let row: String = sqlx::query_scalar(
                    "INSERT INTO spend_budgets (scope_kind, scope_ref, period, user_id, limit_usd, warn_ratio, warned_at, paused_at, updated_at)
                     VALUES ($1, $2, $3, $4::uuid, $5::numeric, COALESCE($6::real, 0.8), NULL, NULL, now())
                     ON CONFLICT (scope_kind, scope_ref, period) WHERE scope_kind IN ('space','space_member')
                     DO UPDATE SET user_id = EXCLUDED.user_id, limit_usd = EXCLUDED.limit_usd,
                       warn_ratio = COALESCE($6::real, spend_budgets.warn_ratio), warned_at = NULL, paused_at = NULL,
                       updated_at = EXCLUDED.updated_at
                     RETURNING id::text",
                )
                .bind(&kind)
                .bind(&scope_ref)
                .bind(&period)
                .bind(&actor)
                .bind(js::number_to_string(l))
                .bind(warn)
                .fetch_one(&mut *tx)
                .await?;
                if kind == "space_member" {
                    sqlx::query(
                        "UPDATE space_member_notices SET warned_at = NULL, paused_at = NULL
                         WHERE workspace_id = $1::uuid AND period = $2",
                    )
                    .bind(&scope_ref)
                    .bind(&period)
                    .execute(&mut *tx)
                    .await?;
                }
                (Some(row), true)
            }
        };
        if changed {
            let mut details = json!({
                "field": "budget", "kind": kind, "period": period,
                "previousValue": previous.map_or(Value::Null, |(l, _)| js::number(l)),
                "newValue": limit.map_or(Value::Null, js::number),
            });
            if let Some(w) = warn {
                details["previousWarnRatio"] = previous.map_or(Value::Null, |(_, pw)| js::number(pw));
                details["warnRatio"] = js::number(w);
            }
            let resource = budget_id.unwrap_or_else(|| id.clone());
            audit(&mut tx, &actor, "space_updated", &id, Some(("spend_budget", &resource)), details).await?;
        }
        tx.commit().await?;
        Ok(Reply::ok(json!({ "budgets": space_budget_statuses(sp.db, &id, &actor).await? })))
    }
    .await)
}

/// `spaceBudgetStatuses`: the space's budgets with their spend this period;
/// the member cap shows `member`'s own share and notices.
async fn space_budget_statuses(db: &PgPool, ws: &str, member: &str) -> Out<Vec<Value>> {
    if !is_uuid(ws) {
        return Ok(vec![]);
    }
    let scope_ref = ws.to_lowercase();
    type Row = (
        String,
        Option<String>,
        String,
        String,
        String,
        String,
        String,
        Option<f64>,
        Option<f64>,
        String,
    );
    let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT b.id::text, b.user_id::text, b.scope_kind, b.scope_ref, b.period, b.limit_usd::text, b.warn_ratio::text,
           (extract(epoch FROM COALESCE(n.warned_at, CASE WHEN b.scope_kind = 'space' THEN b.warned_at END)) * 1000)::float8,
           (extract(epoch FROM COALESCE(n.paused_at, CASE WHEN b.scope_kind = 'space' THEN b.paused_at END)) * 1000)::float8,
           {}
         FROM spend_budgets b
         LEFT JOIN space_member_notices n ON b.scope_kind = 'space_member'
           AND n.workspace_id::text = b.scope_ref AND n.user_id = $2::uuid AND n.period = b.period
         WHERE b.scope_kind IN ('space','space_member') AND b.scope_ref = $1
         ORDER BY CASE b.scope_kind WHEN 'space' THEN 4 ELSE 5 END, b.period",
        iso("b.updated_at")
    )))
    .bind(&scope_ref)
    .bind(member)
    .fetch_all(db)
    .await?;
    let now = chrono::Utc::now();
    let mut out = vec![];
    for (id, user_id, kind, scope, period, limit, warn, warned, paused, updated) in rows {
        let (start, end) = period_bounds(&period, now);
        let (total, estimated, unknown): (f64, f64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(total_cost), 0)::float8,
               COALESCE(SUM(CASE WHEN COALESCE(metadata->>'costSource', 'estimated') = 'estimated' THEN total_cost ELSE 0 END), 0)::float8,
               COUNT(*) FILTER (WHERE metadata->>'costSource' = 'unknown')
             FROM cost_log WHERE workspace_id = $1::uuid AND funding = 'sponsor' AND created_at >= to_timestamp($2::float8 / 1000)
               AND ($3::uuid IS NULL OR user_id = $3::uuid)",
        )
        .bind(&scope)
        .bind({
            #[allow(clippy::cast_precision_loss)]
            let ms = start.timestamp_millis() as f64;
            ms
        })
        .bind((kind == "space_member").then_some(member))
        .fetch_one(db)
        .await?;
        let limit = limit.parse::<f64>().unwrap_or(f64::NAN);
        let warn = warn.parse::<f64>().unwrap_or(f64::NAN);
        #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
        let start_ms = start.timestamp_millis() as f64;
        let paused = paused.filter(|p| *p >= start_ms);
        let warned = warned.filter(|w| *w >= start_ms);
        let state = if paused.is_some() || total >= limit {
            "paused"
        } else if warned.is_some() || total >= limit * warn {
            "warned"
        } else {
            "ok"
        };
        let iso_ms = |ms: f64| {
            #[allow(clippy::cast_possible_truncation)]
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms.round() as i64)
                .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        };
        out.push(json!({
            "id": id,
            "userId": user_id,
            "scopeKind": kind,
            "scopeRef": scope,
            "scopeName": null,
            "period": period,
            "limitUsd": js::number(limit),
            "warnRatio": js::number(warn),
            "spentUsd": js::number(total),
            "estimatedUsd": js::number(estimated),
            "unmeasuredCalls": unknown,
            "unmeasured": unknown > 0,
            "percent": if limit > 0.0 { js::number(((total / limit) * 1000.0 + 0.5).floor() / 10.0) } else { json!(0) },
            "state": state,
            "periodStart": start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "resetsAt": end.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "pausedAt": paused.and_then(iso_ms),
            "warnedAt": warned.and_then(iso_ms),
            "updatedAt": updated,
        }));
    }
    Ok(out)
}

/// `periodStart` / `periodEnd` (UTC days and months).
fn period_bounds(
    period: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) {
    use chrono::{Datelike, Months, NaiveDate, TimeDelta};
    let day = now.date_naive();
    let start = if period == "day" {
        day
    } else {
        NaiveDate::from_ymd_opt(day.year(), day.month(), 1).unwrap_or(day)
    };
    let end = if period == "day" {
        start + TimeDelta::days(1)
    } else {
        start.checked_add_months(Months::new(1)).unwrap_or(start)
    };
    let at = |d: NaiveDate| d.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc();
    (at(start), at(end))
}

// ── activity ─────────────────────────────────────────────────────────────

/// `GET /api/spaces/{id}/activity`: `listActivity`.
pub(crate) async fn activity(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let params: Vec<(String, String)> =
            serde_urlencoded::from_str(query.as_deref().unwrap_or("")).unwrap_or_default();
        let get = |k: &str| params.iter().rev().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        let limit = match get("limit") {
            None => None,
            Some(raw) => match js::string_to_number(&raw) {
                Some(n) if n.fract() == 0.0 && n.is_finite() => Some(n),
                _ => return refuse("invalid_input", "limit must be an integer"),
            },
        };
        let before = match get("before") {
            None => None,
            Some(raw) => match parse_js_date(&raw) {
                Some(ms) => Some(ms),
                None => return refuse("invalid_input", "before must be a timestamp"),
            },
        };
        let mut c = sp.db.acquire().await?;
        let (m, _) = authorize(&mut c, &sp, &actor, &id, "read", false).await?;
        #[allow(clippy::cast_possible_truncation)]
        let limit = limit.unwrap_or(50.0).clamp(1.0, 200.0) as i64;
        let guest = m.scope.clone();
        if guest.as_ref().is_some_and(|g| g.rooms.is_empty()) {
            return Ok(Reply::ok(json!({ "activity": [] })));
        }
        type Row = (String, String, Option<String>, Option<String>, Option<String>, Option<String>, Option<Jsonb>, String);
        let rows: Vec<Row> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT a.id::text, a.action::text, a.user_id, u.username, a.resource_type, a.resource_id, a.details::text, {}
             FROM audit_log a LEFT JOIN users u ON u.id::text = a.user_id
             WHERE a.workspace_id = $1::uuid
               AND ($2::float8 IS NULL OR a.created_at < to_timestamp($2::float8 / 1000))
               AND ($3::text[] IS NULL OR (a.resource_type = 'room' AND a.resource_id = ANY($3)))
             ORDER BY a.created_at DESC, a.id DESC LIMIT $4",
            iso("a.created_at")
        )))
        .bind(&id)
        .bind(before)
        .bind(guest.as_ref().map(|g| g.rooms.clone()))
        .bind(limit)
        .fetch_all(&mut *c)
        .await?;
        let visible = match &guest {
            Some(scope) => Some(members_visible_to_guest(&mut c, &id, &actor, scope).await?),
            None => None,
        };
        let activity: Vec<Value> = rows
            .into_iter()
            .map(|(rid, action, user_id, username, rtype, rres, details, created)| {
                let mut details = details.map(|d| d.0);
                let (user_id, username) = match &visible {
                    None => (user_id, username),
                    Some(visible) => {
                        if let Some(Value::Object(d)) = &mut details {
                            d.remove("impersonatedBy");
                            if let Some(Value::Array(ms)) = d.get_mut("members") {
                                ms.retain(|m| m.as_str().is_some_and(|m| visible.iter().any(|v| v == m)));
                            } else {
                                d.remove("members");
                            }
                        }
                        let named = user_id.as_ref().is_some_and(|u| visible.contains(u));
                        if named { (user_id, username) } else { (None, None) }
                    }
                };
                json!({
                    "id": rid, "action": action, "userId": user_id, "username": username,
                    "resourceType": rtype, "resourceId": rres, "details": details, "createdAt": created,
                })
            })
            .collect();
        Ok(Reply::ok(json!({ "activity": activity })))
    }
    .await)
}

/// `new Date(raw).getTime()` for the forms clients send: ISO 8601 date or
/// date-time (`Z` or offset; a date-time without one is UTC here, as the
/// backend runs with `TZ=UTC`). `None` for an invalid date.
pub(crate) fn parse_js_date(raw: &str) -> Option<f64> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime};
    let ms = |d: DateTime<chrono::Utc>| {
        #[allow(clippy::cast_precision_loss)]
        let v = d.timestamp_millis() as f64;
        v
    };
    if let Ok(d) = DateTime::parse_from_rfc3339(raw) {
        return Some(ms(d.to_utc()));
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(raw, f) {
            return Some(ms(d.and_utc()));
        }
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| ms(d.and_utc()))
}

// ── invites (invites.ts) ─────────────────────────────────────────────────

/// `creatorMayInvite()`, for the invite row aliased `i`.
pub(crate) const CREATOR_MAY_INVITE: &str = "EXISTS (SELECT 1 FROM workspace_members cm
    WHERE cm.workspace_id = i.workspace_id AND cm.user_id = i.created_by AND cm.role IN ('owner'))";

/// `GET /api/spaces/{id}/invites`: `listInvites`.
pub(crate) async fn invites(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        require_can(membership_of(&sp, &actor, &id).await?, "manage_invites")?;
        let rows: Vec<Jsonb> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT json_build_object('id', i.id, 'role', i.role, 'scope', i.scope, 'createdBy', i.created_by,
               'createdByName', u.username, 'expiresAt', {}, 'maxUses', i.max_uses, 'useCount', i.use_count,
               'revokedAt', {}, 'createdAt', {})::text
             FROM workspace_invites i LEFT JOIN users u ON u.id = i.created_by
             WHERE i.workspace_id = $1::uuid ORDER BY i.created_at DESC",
            iso("i.expires_at"),
            iso("i.revoked_at"),
            iso("i.created_at")
        )))
        .bind(&id)
        .fetch_all(sp.db)
        .await?;
        Ok(Reply::ok(json!({ "invites": rows.into_iter().map(|r| r.0).collect::<Vec<_>>() })))
    }
    .await)
}

/// `POST /api/spaces/{id}/invites`: `createInvite` plus the links.
pub(crate) async fn create_invite(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["role", "scope", "expiresInHours", "maxUses"])?;
        let role = literal(&b, "role", &["editor", "commenter", "viewer", "guest"], true)?
            .unwrap_or_default()
            .to_owned();
        let scope_in = match b.get("scope") {
            None => None,
            Some(v @ Value::Object(o)) if o.keys().all(|k| k == "rooms" || k == "folders")
                && o.values().all(|x| x.as_array().is_some_and(|a| a.iter().all(Value::is_string))) => Some(v.clone()),
            Some(_) => return Err(invalid()),
        };
        let hours_in = match b.get("expiresInHours") {
            None => None,
            Some(Value::Number(n)) if n.as_f64().is_some_and(|h| h >= 0.0) => n.as_f64(),
            Some(_) => return Err(invalid()),
        };
        let max_uses = match b.get("maxUses") {
            None => 1,
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v @ 1..=100) => v,
                _ => return Err(invalid()),
            },
            Some(_) => return Err(invalid()),
        };
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        if scope_in.is_some() && role != "guest" {
            return refuse("invalid_input", "Only a guest invite has a scope");
        }
        let max_ttl = sp.number("spaces.inviteMaxTtlHours", 720.0);
        let hours = hours_in.unwrap_or(168.0).clamp(1.0, max_ttl);
        let token = generate_token::<32>().map_err(|e| Failure::internal(e.to_string()))?;
        #[allow(clippy::cast_possible_truncation)]
        let expires_ms = chrono::Utc::now().timestamp_millis() + (hours * 3_600_000.0) as i64;
        let mut tx = sp.db.begin().await?;
        let read = Read { lock: Some("SHARE"), any_account: false };
        require_can(membership(&mut tx, sp.hosts(), &actor, &id, read).await?, "manage_invites")?;
        let archived: Option<bool> = sqlx::query_scalar("SELECT archived_at IS NOT NULL FROM workspaces WHERE id = $1::uuid LIMIT 1")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
        if archived == Some(true) {
            return refuse("archived", "This space is archived");
        }
        let scope = if role == "guest" {
            Some(guest_scope_for_write(&mut tx, &id, scope_in.as_ref().unwrap_or(&Value::Null)).await?)
        } else {
            None
        };
        let (invite_id, expires_at): (String, String) = sqlx::query_as(AssertSqlSafe(format!(
            "INSERT INTO workspace_invites (workspace_id, role, scope, token_hash, created_by, expires_at, max_uses)
             VALUES ($1::uuid, $2, $3::jsonb, $4, $5::uuid, to_timestamp($6::float8 / 1000), $7)
             RETURNING id::text, {}",
            iso("expires_at")
        )))
        .bind(&id)
        .bind(&role)
        .bind(scope.as_ref().map(|s| s.to_json().to_string()))
        .bind(sha256_hex(token.as_bytes()))
        .bind(&actor)
        .bind({
            #[allow(clippy::cast_precision_loss)]
            let v = expires_ms as f64;
            v
        })
        .bind(i32::try_from(max_uses).unwrap_or(1))
        .fetch_one(&mut *tx)
        .await?;
        let mut details = json!({ "role": role, "expiresAt": expires_at, "maxUses": max_uses });
        if let Some(scope) = &scope {
            details["scope"] = scope.to_json();
        }
        audit(&mut tx, &actor, "space_invite_created", &id, Some(("space_invite", &invite_id)), details).await?;
        tx.commit().await?;
        let base = sp.public_link_base();
        let url = (!base.is_empty()).then(|| format!("{base}/join/{token}"));
        let federated = match &url {
            Some(url) if sp.hosts() => federated_invite_url(&state, url).await,
            _ => None,
        };
        Ok(Reply::status(
            StatusCode::CREATED,
            json!({
                "id": invite_id, "token": token, "role": role, "expiresAt": expires_at, "maxUses": max_uses,
                "url": url, "federatedUrl": federated,
            }),
        ))
    }
    .await)
}

/// `federatedInviteUrl`: the link with this install's id in the fragment.
async fn federated_invite_url(state: &Arc<AppState>, url: &str) -> Option<String> {
    match crate::federation::instance_id(state).await {
        Ok(id) => Some(format!("{url}#octipus={id}")),
        Err(err) => {
            tracing::error!(%err, "Invite created without a federation fingerprint");
            None
        }
    }
}

/// `DELETE /api/spaces/{id}/invites/{inviteId}`: `revokeInvite`.
pub(crate) async fn revoke_invite(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((id, invite)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let mut tx = sp.db.begin().await?;
        let read = Read { lock: Some("SHARE"), any_account: false };
        require_can(membership(&mut tx, sp.hosts(), &actor, &id, read).await?, "manage_invites")?;
        if !is_uuid(&invite) {
            return refuse("not_found", "Invite not found");
        }
        let row: Option<(bool,)> = sqlx::query_as(
            "SELECT revoked_at IS NOT NULL FROM workspace_invites WHERE id = $1::uuid AND workspace_id = $2::uuid LIMIT 1",
        )
        .bind(&invite)
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        match row {
            None => return refuse("not_found", "Invite not found"),
            Some((true,)) => {}
            Some((false,)) => {
                sqlx::query("UPDATE workspace_invites SET revoked_at = now() WHERE id = $1::uuid AND workspace_id = $2::uuid")
                    .bind(&invite)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                audit(&mut tx, &actor, "space_invite_revoked", &id, Some(("space_invite", &invite)), json!({})).await?;
            }
        }
        tx.commit().await?;
        Ok(Reply::ok(json!({ "success": true })))
    }
    .await)
}

pub(crate) fn token_ok(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `GET /api/invites/{token}` (public): `previewInvite`.
pub(crate) async fn preview_invite(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Result<Reply, Failure> {
    let missing = || {
        Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Invite not found or expired" }),
        )
    };
    if !token_ok(&token) {
        return Ok(missing());
    }
    let row: Option<Jsonb> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('spaceName', w.name, 'inviterName', u.username, 'role', i.role, 'expiresAt', {})::text
         FROM workspace_invites i JOIN workspaces w ON w.id = i.workspace_id LEFT JOIN users u ON u.id = i.created_by
         WHERE i.token_hash = $1 AND i.revoked_at IS NULL AND i.expires_at > now() AND i.use_count < i.max_uses
           AND w.kind = 'shared' AND w.archived_at IS NULL AND {CREATOR_MAY_INVITE} LIMIT 1",
        iso("i.expires_at")
    )))
    .bind(sha256_hex(token.as_bytes()))
    .fetch_optional(state.db()?)
    .await?;
    Ok(row.map_or_else(missing, |r| Reply::ok(r.0)))
}

/// `POST /api/invites/{token}/accept`: `acceptInvite`.
pub(crate) async fn accept_invite(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(token): Path<String>,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        let mut tx = sp.db.begin().await?;
        let accepted = accept_in_tx(&mut tx, &sp, &actor, &token).await?;
        tx.commit().await?;
        after_accepted(&sp, &actor, &accepted).await;
        Ok(Reply::ok(json!({
            "workspaceId": accepted.workspace_id, "role": accepted.role, "alreadyMember": accepted.already_member,
        })))
    }
    .await)
}

/// `AcceptedInvite`.
pub(crate) struct Accepted {
    pub(crate) workspace_id: String,
    pub(crate) role: String,
    pub(crate) already_member: bool,
}

/// `acceptInviteInTx`: the use taken and the membership written in the
/// caller's transaction (registration redeems an invite with the account).
pub(crate) async fn accept_in_tx(
    tx: &mut PgConnection,
    sp: &Sp<'_>,
    actor: &str,
    token: &str,
) -> Out<Accepted> {
    if !is_uuid(actor) || !token_ok(token) {
        return refuse("not_found", "Invite not found or expired");
    }
    let taken: Option<(String, String, String, Option<Jsonb>, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE workspace_invites i SET use_count = i.use_count + 1
         WHERE i.token_hash = $1 AND i.revoked_at IS NULL AND i.expires_at > now() AND i.use_count < i.max_uses
           AND {CREATOR_MAY_INVITE}
         RETURNING i.id::text, i.workspace_id::text, i.role, i.scope::text, i.created_by::text"
    )))
    .bind(sha256_hex(token.as_bytes()))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((invite_id, ws, role, scope, created_by)) = taken else {
        return refuse("not_found", "Invite not found or expired");
    };
    let added = add_member_in_tx(
        tx,
        sp,
        &ws,
        actor,
        &role,
        scope.as_deref(),
        Some(&created_by),
    )
    .await?;
    if !added {
        // An existing member keeps their role; the use goes back.
        sqlx::query("UPDATE workspace_invites SET use_count = use_count - 1 WHERE id = $1::uuid")
            .bind(&invite_id)
            .execute(&mut *tx)
            .await?;
        let existing = membership(tx, sp.hosts(), actor, &ws, Read::default()).await?;
        return Ok(Accepted {
            workspace_id: ws,
            role: existing.map_or(role, |m| m.role),
            already_member: true,
        });
    }
    audit(
        tx,
        actor,
        "space_invite_accepted",
        &ws,
        Some(("space_invite", &invite_id)),
        json!({ "role": role, "invitedBy": created_by }),
    )
    .await?;
    Ok(Accepted {
        workspace_id: ws,
        role,
        already_member: false,
    })
}

/// `afterInviteAccepted`, once the accept committed.
pub(crate) async fn after_accepted(sp: &Sp<'_>, actor: &str, a: &Accepted) {
    if a.already_member {
        return;
    }
    tracing::info!(
        workspace_id = a.workspace_id,
        user_id = actor,
        role = a.role,
        "Space invite accepted"
    );
    // `onMembershipGranted`: the data sources resume when they may write.
    if sync_data_sources(sp, &a.workspace_id, actor).await.is_err() {
        tracing::error!(
            workspace_id = a.workspace_id,
            "Resuming data sources after a join failed"
        );
    }
    crate::collab_host::membership_changed(sp.state, &a.workspace_id, actor).await;
}

/// `addMemberInTx`: false when already a member.
async fn add_member_in_tx(
    c: &mut PgConnection,
    sp: &Sp<'_>,
    ws: &str,
    user: &str,
    role: &str,
    scope: Option<&Value>,
    invited_by: Option<&str>,
) -> Out<bool> {
    let space: Option<(bool,)> = sqlx::query_as(
        "SELECT archived_at IS NOT NULL FROM workspaces WHERE id = $1::uuid AND kind = 'shared' FOR UPDATE",
    )
    .bind(ws)
    .fetch_optional(&mut *c)
    .await?;
    match space {
        None => return refuse("not_found", "Space not found"),
        Some((true,)) => return refuse("archived", "This space is archived"),
        Some((false,)) => {}
    }
    let read = Read {
        lock: None,
        any_account: true,
    };
    if membership(c, sp.hosts(), user, ws, read).await?.is_some() {
        return Ok(false);
    }
    #[allow(clippy::cast_possible_truncation)]
    let max = sp.number("spaces.maxMembers", 50.0) as i64;
    if member_count(c, ws).await? >= max {
        return refuse("space_full", "This space has reached its member limit");
    }
    let scope = stored_guest_scope(role, scope).map(|s| s.to_json().to_string());
    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO workspace_members (workspace_id, user_id, role, scope, invited_by)
         VALUES ($1::uuid, $2::uuid, $3, $4::jsonb, $5::uuid) ON CONFLICT DO NOTHING RETURNING user_id::text",
    )
    .bind(ws)
    .bind(user)
    .bind(role)
    .bind(scope)
    .bind(invited_by)
    .fetch_optional(&mut *c)
    .await?;
    Ok(inserted.is_some())
}

// ── GitHub token (github-token.ts) ───────────────────────────────────────

const GITHUB_SECRET: &str = "connector_github_access_token";

/// `GET /api/spaces/{id}/github`: `getSpaceGithub`.
pub(crate) async fn github(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        // `memberPrincipal`, then `secrets.list` (read; nothing for a guest).
        let m = require_can(membership_of(&sp, &actor, &id).await?, "read")?;
        let row: Option<(String, String)> = if m.scope.is_some() {
            None
        } else {
            sqlx::query_as(AssertSqlSafe(format!(
                "SELECT user_id, {} FROM vault WHERE scope = 'space' AND workspace_id = $1::uuid AND is_active
                   AND name = $2 ORDER BY name LIMIT 1",
                iso("updated_at")
            )))
            .bind(&id)
            .bind(GITHUB_SECRET)
            .fetch_optional(sp.db)
            .await?
        };
        let Some((stored_by, updated_at)) = row else {
            return Ok(Reply::ok(json!({ "connected": false, "connectedBy": null, "connectedAt": null })));
        };
        let mut c = sp.db.acquire().await?;
        let names = display_names(&mut c, std::slice::from_ref(&stored_by)).await?;
        Ok(Reply::ok(json!({
            "connected": true,
            "connectedBy": names.into_iter().next().map(|(_, n)| n),
            "connectedAt": updated_at,
        })))
    }
    .await)
}

/// `requireOwner` of github-token.ts.
async fn require_owner(sp: &Sp<'_>, actor: &str, ws: &str) -> Out<()> {
    require_member(sp, actor, ws, "manage_space")
        .await
        .map(|_| ())
}

async fn github_audit(sp: &Sp<'_>, actor: &str, ws: &str, connected: bool) -> Out<()> {
    let mut c = sp.db.acquire().await?;
    audit(
        &mut c,
        actor,
        "space_updated",
        ws,
        Some(("space_github", "github")),
        json!({ "github": true, "connected": connected }),
    )
    .await
}

/// `PUT /api/spaces/{id}/github`: `setSpaceGithubToken`.
pub(crate) async fn set_github(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(async {
        let b = object(&bytes, &["token"])?;
        let token = string(&b, "token", (1, 400), true)?.unwrap_or_default();
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        require_owner(&sp, &actor, &id).await?;
        let value = js_trim(token);
        if value.is_empty() {
            return refuse("invalid_input", "Paste a GitHub token");
        }
        if value.chars().any(char::is_whitespace) || js::utf16_len(value) > 400 {
            return refuse("invalid_input", "That does not look like a GitHub token");
        }
        let keys = state
            .native
            .as_ref()
            .ok_or_else(|| Failure::internal("native route without a database"))?
            .vault_keys()
            .await?;
        let ct = keys
            .encrypt_for_row(
                VaultKeyRow { scope: "space", user_id: &actor, workspace_id: Some(&id) },
                value,
            )
            .map_err(|e| Failure::internal(e.to_string()))?;
        let mut tx = sp.db.begin().await?;
        sqlx::query("DELETE FROM vault WHERE scope = 'space' AND workspace_id = $1::uuid AND name = $2")
            .bind(&id)
            .bind(GITHUB_SECRET)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO vault (scope, user_id, workspace_id, name, credential_type, encrypted_value,
               encryption_iv, encryption_auth_tag, key_version, tags)
             VALUES ('space', $1, $2::uuid, $3, 'api_key', $4, $5, $6, $7, ARRAY['space-secret'])",
        )
        .bind(&actor)
        .bind(&id)
        .bind(GITHUB_SECRET)
        .bind(&ct.encrypted_value)
        .bind(&ct.encryption_iv)
        .bind(&ct.encryption_auth_tag)
        .bind(ct.key_version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        github_audit(&sp, &actor, &id, true).await?;
        Ok(Reply::ok(json!({ "connected": true })))
    }
    .await)
}

/// `DELETE /api/spaces/{id}/github`: `removeSpaceGithubToken`.
pub(crate) async fn remove_github(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(async {
        let actor = actor(&p)?;
        let sp = Sp::new(&state).await?;
        require_owner(&sp, &actor, &id).await?;
        let removed: Vec<bool> = sqlx::query_scalar(
            "DELETE FROM vault WHERE scope = 'space' AND workspace_id = $1::uuid AND name = $2 RETURNING is_active",
        )
        .bind(&id)
        .bind(GITHUB_SECRET)
        .fetch_all(sp.db)
        .await?;
        let removed = removed.into_iter().filter(|a| *a).count();
        if removed > 0 {
            github_audit(&sp, &actor, &id, false).await?;
        }
        Ok(Reply::ok(json!({ "removed": removed })))
    }
    .await)
}

// ── file leases ("Ben is editing", src/core/docs/file-leases.ts) ─────────

/// A live lease row: path, holder id, holder username, holder kind, expiry
/// (ISO).
type LeaseRow = (String, String, Option<String>, String, String);

/// `liveLeases` joined with `userNames`, by path.
async fn live_leases(db: &PgPool, ws: &str) -> Out<Vec<LeaseRow>> {
    Ok(sqlx::query_as(AssertSqlSafe(format!(
        "SELECT l.path, l.holder_user_id::text, u.username, l.holder_kind, {}
         FROM file_leases l LEFT JOIN users u ON u.id = l.holder_user_id
         WHERE l.workspace_id = $1::uuid AND l.expires_at > now() ORDER BY l.path",
        iso("l.expires_at")
    )))
    .bind(ws)
    .fetch_all(db)
    .await?)
}

/// `leaseViews`, or for a guest `leasesForMember`: the leases of their
/// folders only, holders named only when among the members of their rooms.
async fn lease_views(
    sp: &Sp<'_>,
    ws: &str,
    user: &str,
    m: &Membership,
    rows: &[LeaseRow],
) -> Out<Vec<Value>> {
    let visible = match &m.scope {
        Some(scope) => {
            let mut c = sp.db.acquire().await?;
            Some((
                scope.folders.clone(),
                members_visible_to_guest(&mut c, ws, user, scope).await?,
            ))
        }
        None => None,
    };
    Ok(rows
        .iter()
        .filter(|(path, ..)| {
            visible
                .as_ref()
                .is_none_or(|(folders, _)| path_in_folders(path, folders))
        })
        .map(|(path, holder, name, kind, expires)| {
            let shown = visible.as_ref().is_none_or(|(_, v)| v.contains(holder));
            lease_view(
                path,
                shown.then_some((holder, name.as_deref())),
                kind,
                expires,
            )
        })
        .collect())
}

fn lease_view(
    path: &str,
    holder: Option<(&str, Option<&str>)>,
    kind: &str,
    expires: &str,
) -> Value {
    json!({
        "path": path,
        "holderUserId": holder.map(|h| h.0),
        "holderName": holder.and_then(|h| h.1),
        "holderKind": kind,
        "expiresAt": expires,
    })
}

/// `GET /api/spaces/{id}/file-leases`: `listLeases` + `leasesForMember`.
pub(crate) async fn file_leases(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    done(
        async {
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            let m = require_can(membership_of(&sp, &actor, &id).await?, "read")?;
            let rows = live_leases(sp.db, &id).await?;
            let leases = lease_views(&sp, &id, &actor, &m, &rows).await?;
            Ok(Reply::ok(json!({ "leases": leases })))
        }
        .await,
    )
}

/// `normalizeLeasePath` (no root): `input` relative to the space's files
/// root, `/`-separated, without `.` segments or a trailing slash; a path that
/// climbs out of the root is refused.
fn normalize_lease_path(input: &str) -> Out<String> {
    if input.contains('\0') {
        return refuse("invalid_input", "A path cannot contain NUL");
    }
    let path = js_trim(&input.replace('\\', "/")).to_owned();
    // `posix.normalize('/' + path)`, leading and trailing slashes cut.
    let mut parts: Vec<&str> = vec![];
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return refuse(
            "invalid_input",
            "A lease names a file or directory, not the space root",
        );
    }
    // `posix.normalize(path).split('/')[0] === '..'`: a relative path whose
    // normal form starts by climbing.
    if !path.starts_with('/') {
        let mut depth = 0usize;
        let mut climbs = false;
        for seg in path.split('/') {
            match seg {
                "" | "." => {}
                ".." if depth == 0 => {
                    climbs = true;
                    break;
                }
                ".." => depth -= 1,
                _ => depth += 1,
            }
        }
        if climbs {
            return refuse("invalid_input", "The path is outside the space");
        }
    }
    Ok(parts.join("/"))
}

/// `leasePath` (`canonicalLeasePath`): the lexical lease path resolved
/// through the space's files root, links followed, and made relative again.
fn lease_path(sp: &Sp<'_>, ws: &str, raw: &str) -> Out<String> {
    let lexical = normalize_lease_path(raw)?;
    let config = super::tools::workspace_config(&sp.settings.service);
    let fs = octipus_tools::workspace_fs::WorkspaceFs::for_space(&config, ws, None)
        .map_err(Failure::internal)?;
    let outside = || refuse("invalid_input", "The path is outside the space");
    let Ok(real) = fs.resolve(&lexical) else {
        return outside();
    };
    match fs.space_relative(&real) {
        Some(rel) => normalize_lease_path(&rel),
        None => outside(),
    }
}

/// `ancestorsOf`: the directories above `path` (`a/b/c` → `a`, `a/b`).
fn ancestors_of(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    (1..parts.len()).map(|i| parts[..i].join("/")).collect()
}

/// `acquireLease` for a member in the web: under the space's lock, expired
/// leases go, a live lease of another holder on the path, above it or under
/// it refuses, else the lease is taken or renewed (`takeLease`). `Err` rows
/// are the holders in the way.
///
/// The lock is a transaction-scoped advisory lock (Node: an in-process
/// mutex per space and path), so it also holds across processes.
// ponytail: no path locks against agent file writes; the Rust agent file
// tools do not check leases yet (they are advisory there, as Node's shell).
async fn acquire_lease(
    sp: &Sp<'_>,
    ws: &str,
    path: &str,
    user: &str,
) -> Out<Result<LeaseRow, Vec<LeaseRow>>> {
    let ttl = sp.number("spaces.fileLeaseTtlSeconds", 180.0).trunc();
    let mut tx = sp.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('file-leases:' || $1, 0))")
        .bind(ws)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM file_leases WHERE workspace_id = $1::uuid AND expires_at < now()")
        .bind(ws)
        .execute(&mut *tx)
        .await?;
    let escaped: String = path
        .chars()
        .flat_map(|c| match c {
            '\\' | '%' | '_' => vec!['\\', c],
            c => vec![c],
        })
        .collect();
    let mut exact = ancestors_of(path);
    exact.push(path.to_owned());
    // `leaseConflicts(…, { recursive: true })`: the path, its ancestors,
    // and anything under it; one row per path, the holder's own skipped.
    let conflicts: Vec<LeaseRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT DISTINCT ON (l.path) l.path, l.holder_user_id::text, u.username, l.holder_kind, {}
         FROM file_leases l LEFT JOIN users u ON u.id = l.holder_user_id
         WHERE l.workspace_id = $1::uuid AND l.expires_at > now()
           AND (l.path = ANY($2) OR l.path LIKE $3)
           AND NOT (l.holder_user_id = $4::uuid AND l.holder_kind = 'human' AND l.agent_id IS NULL)
         ORDER BY l.path",
        iso("l.expires_at")
    )))
    .bind(ws)
    .bind(&exact)
    .bind(format!("{escaped}/%"))
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    if !conflicts.is_empty() {
        tx.commit().await?;
        return Ok(Err(conflicts));
    }
    let taken: Option<LeaseRow> = sqlx::query_as(AssertSqlSafe(format!(
        "WITH t AS (
           INSERT INTO file_leases (workspace_id, path, holder_user_id, holder_kind, agent_id, expires_at)
           VALUES ($1::uuid, $2, $3::uuid, 'human', NULL, now() + make_interval(secs => $4))
           ON CONFLICT (workspace_id, path) DO UPDATE SET
             holder_user_id = EXCLUDED.holder_user_id, holder_kind = EXCLUDED.holder_kind, agent_id = NULL,
             acquired_at = CASE WHEN file_leases.expires_at <= now() THEN now() ELSE file_leases.acquired_at END,
             renewed_at = now(), expires_at = EXCLUDED.expires_at
           WHERE file_leases.expires_at <= now() OR (file_leases.holder_user_id = $3::uuid
             AND file_leases.holder_kind = 'human' AND file_leases.agent_id IS NULL)
           RETURNING *)
         SELECT t.path, t.holder_user_id::text, u.username, t.holder_kind, {}
         FROM t LEFT JOIN users u ON u.id = t.holder_user_id",
        iso("t.expires_at")
    )))
    .bind(ws)
    .bind(path)
    .bind(user)
    .bind(ttl)
    .fetch_optional(&mut *tx)
    .await?;
    let out = match taken {
        Some(row) => Ok(row),
        None => Err(sqlx::query_as(AssertSqlSafe(format!(
            "SELECT l.path, l.holder_user_id::text, u.username, l.holder_kind, {}
             FROM file_leases l LEFT JOIN users u ON u.id = l.holder_user_id
             WHERE l.workspace_id = $1::uuid AND l.expires_at > now() AND l.path = $2",
            iso("l.expires_at")
        )))
        .bind(ws)
        .bind(path)
        .fetch_all(&mut *tx)
        .await?),
    };
    tx.commit().await?;
    Ok(out)
}

fn row_view((path, holder, name, kind, expires): &LeaseRow) -> Value {
    lease_view(path, Some((holder, name.as_deref())), kind, expires)
}

/// `POST /api/spaces/{id}/file-leases`: take the lease, or renew it
/// (`renew: true` refuses when it was lost).
pub(crate) async fn take_lease(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    done(
        async {
            let b = object(&bytes, &["path", "renew"])?;
            let raw = string(&b, "path", (1, 4096), true)?.unwrap_or_default();
            let renew = boolean(&b, "renew")?.unwrap_or(false);
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            require_member(&sp, &actor, &id, "write").await?;
            let path = lease_path(&sp, &id, raw)?;
            if renew {
                let held: Option<(i32,)> = sqlx::query_as(
                    "SELECT 1 FROM file_leases WHERE workspace_id = $1::uuid AND path = $2
                       AND expires_at > now() AND holder_user_id = $3::uuid
                       AND holder_kind = 'human' AND agent_id IS NULL",
                )
                .bind(&id)
                .bind(&path)
                .bind(&actor)
                .fetch_optional(sp.db)
                .await?;
                let renewed = match held {
                    Some(_) => acquire_lease(&sp, &id, &path, &actor).await?.ok(),
                    None => None,
                };
                if renewed.is_some() {
                    leases_changed(&state, &id);
                }
                return Ok(match renewed {
                    Some(row) => Reply::ok(json!({ "lease": row_view(&row) })),
                    None => Reply::status(
                        StatusCode::CONFLICT,
                        json!({ "error": "The lease expired and is held by someone else now", "code": "lease_lost" }),
                    ),
                });
            }
            Ok(match acquire_lease(&sp, &id, &path, &actor).await? {
                Ok(row) => {
                    leases_changed(&state, &id);
                    Reply::ok(json!({ "lease": row_view(&row) }))
                }
                Err(held) => Reply::status(
                    StatusCode::CONFLICT,
                    json!({
                        "error": format!("{path} is being edited by someone else"),
                        "code": "lease_held",
                        "heldBy": held.iter().map(row_view).collect::<Vec<_>>(),
                    }),
                ),
            })
        }
        .await,
    )
}

/// `DELETE /api/spaces/{id}/file-leases?path=`: drop the caller's lease.
pub(crate) async fn release_lease(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    done(
        async {
            let params: Vec<(String, String)> =
                serde_urlencoded::from_str(query.as_deref().unwrap_or("")).unwrap_or_default();
            let raw = params
                .iter()
                .rev()
                .find(|(k, _)| k == "path")
                .map(|(_, v)| v.clone())
                .filter(|v| (1..=4096).contains(&js::utf16_len(v)))
                .ok_or_else(|| Refusal::Fail(Failure::Validation("query".into())))?;
            let actor = actor(&p)?;
            let sp = Sp::new(&state).await?;
            require_member(&sp, &actor, &id, "read").await?;
            let path = lease_path(&sp, &id, &raw)?;
            let dropped = sqlx::query(
                "DELETE FROM file_leases WHERE workspace_id = $1::uuid AND path = $2
                   AND holder_user_id = $3::uuid AND holder_kind = 'human' AND agent_id IS NULL",
            )
            .bind(&id)
            .bind(&path)
            .bind(&actor)
            .execute(sp.db)
            .await?
            .rows_affected()
                > 0;
            if dropped {
                leases_changed(&state, &id);
            }
            Ok(Reply::ok(json!({ "released": dropped })))
        }
        .await,
    )
}

/// `leasesChanged`: publish the space's leases (`publishLeases`) without
/// holding up the reply, and keep the sweeper running.
pub(crate) fn leases_changed(state: &Arc<AppState>, ws: &str) {
    ensure_lease_sweeper(state);
    let state = Arc::clone(state);
    let ws = ws.to_owned();
    tokio::spawn(async move {
        let out = async {
            let sp = Sp::new(&state).await?;
            publish_leases(&sp, &ws).await
        };
        if out.await.is_err() {
            tracing::error!(workspace_id = ws, "Publishing file leases failed");
        }
    });
}

/// `publishLeases`: each connection subscribed to `space:<id>` gets its own
/// view as `file.leases`; a connection whose membership is gone, nothing.
async fn publish_leases(sp: &Sp<'_>, ws: &str) -> Out<()> {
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
    let rows = live_leases(sp.db, ws).await?;
    let mut views: std::collections::HashMap<String, Option<Vec<Value>>> =
        std::collections::HashMap::new();
    for ctx in conns {
        if !views.contains_key(&ctx.user_id) {
            let view = match membership_of(sp, &ctx.user_id, ws).await? {
                Some(m) => Some(lease_views(sp, ws, &ctx.user_id, &m, &rows).await?),
                None => None,
            };
            views.insert(ctx.user_id.clone(), view);
        }
        if let Some(Some(leases)) = views.get(&ctx.user_id) {
            gw.send_to_connection(
                &ctx.connection_id,
                &json!({ "type": "file.leases", "spaceId": ws, "leases": leases }),
            );
        }
    }
    Ok(())
}

/// `ensureSweeper`: once any lease was taken here, expired leases are
/// swept every 30 s and each space that lost one is told.
fn ensure_lease_sweeper(state: &Arc<AppState>) {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let weak = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        tick.tick().await;
        loop {
            tick.tick().await;
            let Some(state) = weak.upgrade() else {
                return;
            };
            let Some(native) = state.native.as_ref() else {
                return;
            };
            let spaces: Result<Vec<String>, _> = sqlx::query_scalar(
                "DELETE FROM file_leases WHERE expires_at < now() RETURNING workspace_id::text",
            )
            .fetch_all(&native.db)
            .await;
            match spaces {
                Ok(mut spaces) => {
                    spaces.sort();
                    spaces.dedup();
                    for ws in spaces {
                        leases_changed(&state, &ws);
                    }
                }
                Err(err) => tracing::error!(%err, "Sweeping expired file leases failed"),
            }
        }
    });
}

/// `pathInGuestFolders`.
fn path_in_folders(rel: &str, folders: &[String]) -> bool {
    let path: Vec<&str> = rel
        .split(['\\', '/'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let path = path.join("/");
    folders
        .iter()
        .any(|f| path == *f || path.starts_with(&format!("{f}/")))
}

// ── request bodies ───────────────────────────────────────────────────────

/// Whether the route takes a JSON body (`rest` follows `/api/spaces`;
/// invites come as `/invites/…`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    let segments: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        (
            &Method::POST,
            [""]
            | [
                _,
                "invites" | "rooms" | "memory" | "file-leases" | "connections",
            ],
        )
        | (&Method::POST, [_, "rooms", _, "messages"])
        | (
            &Method::PATCH,
            [_] | [_, "members" | "connections", _] | [_, "rooms", _] | [_, "rooms", _, "me"],
        )
        | (
            &Method::PUT,
            [_, "agent-edit-mode" | "funding" | "budget" | "github"]
            | [_, "connections", _, "endpoint" | "tools"]
            | [_, "rooms", _, "mode"]
            | [_, "rooms", _, "messages", _, "feedback"],
        ) => segments.first() != Some(&"invites"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_paths_normalize_as_node() {
        let ok = |s: &str| normalize_lease_path(s).ok();
        assert_eq!(ok("plan.md").as_deref(), Some("plan.md"));
        assert_eq!(ok(" ./a//b/../c/ ").as_deref(), Some("a/c"));
        assert_eq!(ok("a\\b").as_deref(), Some("a/b"));
        // An absolute path reads as relative to the root; its `..` stop there.
        assert_eq!(ok("/../x").as_deref(), Some("x"));
        for refused in ["", ".", "/", "../x", "a/../../x", "a\0b"] {
            assert!(ok(refused).is_none(), "{refused:?}");
        }
        assert_eq!(ancestors_of("a/b/c"), ["a", "a/b"]);
        assert!(ancestors_of("a").is_empty());
    }

    #[test]
    fn guest_scope_limits_apply_before_deduplication() {
        let room = "5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c";
        for key in ["rooms", "folders"] {
            let value = if key == "rooms" { room } else { "client" };
            assert!(parse_guest_scope(&json!({key: vec![value; 100]})).is_ok());
            assert!(parse_guest_scope(&json!({key: vec![value; 101]})).is_err());
        }
        assert!(parse_guest_scope(&json!({"folders": ["x".repeat(512)]})).is_ok());
        assert!(parse_guest_scope(&json!({"folders": ["x".repeat(513)]})).is_err());
    }

    #[test]
    fn guest_scope_rejects_malformed_and_traversal_inputs() {
        for input in [
            json!(false),
            json!([]),
            json!({"unexpected": []}),
            json!({"rooms": null}),
            json!({"rooms": [1]}),
            json!({"folders": [""]}),
            json!({"folders": ["."]}),
            json!({"folders": ["client/../private"]}),
            json!({"folders": ["client/./private"]}),
            json!({"folders": ["client\u{0000}private"]}),
        ] {
            assert!(parse_guest_scope(&input).is_err(), "{input}");
            assert_eq!(
                stored_guest_scope("guest", Some(&input)),
                Some(GuestScope::default())
            );
        }
        let folders = vec!["client".to_owned()];
        for path in ["private/client/a", "clients/a", "CLIENT/a"] {
            assert!(!path_in_folders(path, &folders), "{path}");
        }
    }

    #[test]
    fn body_string_boundaries_count_utf16_and_reject_wrong_types() {
        for (value, valid) in [
            (json!("😀"), true),
            (json!("😀x"), false),
            (json!(""), false),
            (Value::Null, false),
            (json!(2), false),
        ] {
            let body = json!({"title": value}).as_object().unwrap().clone();
            assert_eq!(string(&body, "title", (1, 2), true).is_ok(), valid);
        }
        let body = Map::new();
        assert_eq!(string(&body, "title", (1, 2), false).ok(), Some(None));
        assert!(string(&body, "title", (1, 2), true).is_err());
        for body in ["null", "[]", "{", "{\"title\":\"ok\",\"extra\":true}"] {
            assert!(object(&Bytes::copy_from_slice(body.as_bytes()), &["title"]).is_err());
        }
    }

    #[test]
    fn roles_follow_nodes_grant_table() {
        assert!(can(Some("owner"), "manage_space"));
        assert!(can(Some("editor"), "run_agent_write"));
        assert!(!can(Some("editor"), "manage_invites"));
        assert!(can(Some("commenter"), "run_agent"));
        assert!(!can(Some("commenter"), "write"));
        assert!(can(Some("guest"), "comment"));
        assert!(!can(Some("viewer"), "comment"));
        assert!(!can(None, "read"));
        assert!(loses_grant("editor", "commenter"));
        assert!(!loses_grant("commenter", "editor"));
    }

    #[test]
    fn guest_scopes_normalise_like_zod_and_node() {
        let s = parse_guest_scope(&json!({
            "rooms": ["5C5C5C5C-5C5C-4C5C-8C5C-5C5C5C5C5C5C", "5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c"],
            "folders": [" client/brief/ ", "client/brief"],
        }))
        .ok()
        .expect("valid scope");
        assert_eq!(s.rooms, ["5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c"]);
        assert_eq!(s.folders, ["client/brief"]);
        assert_eq!(
            parse_guest_scope(&Value::Null).ok(),
            Some(GuestScope::default())
        );
        let message = |v: Value| match parse_guest_scope(&v) {
            Err(Refusal::Space(_, m)) => m,
            _ => String::new(),
        };
        assert_eq!(
            message(json!({ "rooms": ["x"] })),
            "Invalid guest scope (rooms.0): a room id is a uuid"
        );
        assert_eq!(
            message(json!({ "folders": ["../up"] })),
            "Invalid guest scope folder: \"../up\""
        );
        assert_eq!(stored_guest_scope("editor", None), None);
        assert_eq!(
            stored_guest_scope("guest", Some(&json!({ "rooms": ["bad"] }))),
            Some(GuestScope::default())
        );
    }

    #[test]
    fn guest_folders_match_whole_segments() {
        let folders = vec!["client".to_owned()];
        assert!(path_in_folders("client/a.md", &folders));
        assert!(path_in_folders("./client", &folders));
        assert!(!path_in_folders("clients/a.md", &folders));
    }

    #[test]
    fn dates_parse_like_new_date() {
        assert_eq!(
            parse_js_date("2000-01-01T00:00:00Z"),
            Some(946_684_800_000.0)
        );
        assert_eq!(parse_js_date("2000-01-01"), Some(946_684_800_000.0));
        assert_eq!(parse_js_date("yesterday"), None);
    }

    #[test]
    fn budget_periods_cover_leap_day_and_roll_at_midnight() {
        for (now, period, start, end) in [
            (
                "2024-02-29T23:59:59Z",
                "month",
                "2024-02-01T00:00:00+00:00",
                "2024-03-01T00:00:00+00:00",
            ),
            (
                "2024-02-29T23:59:59Z",
                "day",
                "2024-02-29T00:00:00+00:00",
                "2024-03-01T00:00:00+00:00",
            ),
            (
                "2024-03-01T00:00:00Z",
                "day",
                "2024-03-01T00:00:00+00:00",
                "2024-03-02T00:00:00+00:00",
            ),
            (
                "2025-02-28T23:59:59Z",
                "month",
                "2025-02-01T00:00:00+00:00",
                "2025-03-01T00:00:00+00:00",
            ),
        ] {
            let now = chrono::DateTime::parse_from_rfc3339(now).unwrap().to_utc();
            let (s, e) = period_bounds(period, now);
            assert_eq!(s.to_rfc3339(), start);
            assert_eq!(e.to_rfc3339(), end);
            assert!(s <= now && now < e);
        }
    }

    #[test]
    fn periods_are_utc_days_and_months() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-31T23:00:00Z")
            .map(|d| d.to_utc())
            .unwrap_or_default();
        let (s, e) = period_bounds("month", now);
        assert_eq!(s.to_rfc3339(), "2026-12-01T00:00:00+00:00");
        assert_eq!(e.to_rfc3339(), "2027-01-01T00:00:00+00:00");
        let (s, e) = period_bounds("day", now);
        assert_eq!(s.to_rfc3339(), "2026-12-31T00:00:00+00:00");
        assert_eq!(e.to_rfc3339(), "2027-01-01T00:00:00+00:00");
    }
}
