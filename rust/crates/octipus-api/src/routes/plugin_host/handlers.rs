//! The 35 endpoints of src/api/routes/plugin-host.ts. Each validates its
//! input first (Elysia's schema), then runs through `run`. An endpoint whose
//! service this front does not have yet fails as Node's `run` answers a
//! thrown error (500 `The host API request failed`, audited); owner N1 67921d0e.

use axum::body::Bytes;
use axum::extract::{Path, RawQuery};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::authz::{Authorized, Host, Out, not_native, run};
use super::store::{self, StoreScope};
use super::validate as v;
use super::{iso, note_host_read, raise_session_level};
use crate::pipeline::Failure;

type Obj = Map<String, Value>;

fn invalid() -> Response {
    Failure::Validation("request".into()).into_response()
}

fn body_of(bytes: &[u8], check: fn(&Obj) -> bool) -> Option<Obj> {
    match v::body(bytes)? {
        Value::Object(o) if check(&o) => Some(o),
        _ => None,
    }
}

fn query_of(raw: Option<&str>, check: fn(&Obj) -> bool) -> Option<Obj> {
    v::query(raw).filter(check)
}

/// An endpoint without a native service on this front (see module docs).
async fn handed_over(h: &Host, op: &'static str, scope: &'static str) -> Response {
    run(
        h,
        op,
        Some(scope),
        false,
        |_| async move { Err(not_native(op)) },
    )
    .await
}

/// Handlers whose only input check is their `params.id`.
macro_rules! by_id {
    ($name:ident, $op:literal, $scope:literal, $min:literal, $max:literal) => {
        pub(crate) async fn $name(h: Host, Path(id): Path<String>) -> Response {
            if !v::id(&id, $min, $max) {
                return invalid();
            }
            handed_over(&h, $op, $scope).await
        }
    };
}

/// Handlers with a body schema and nothing else.
macro_rules! with_body {
    ($name:ident, $op:literal, $scope:literal, $check:path) => {
        pub(crate) async fn $name(h: Host, bytes: Bytes) -> Response {
            if body_of(&bytes, $check).is_none() {
                return invalid();
            }
            handed_over(&h, $op, $scope).await
        }
    };
}

/// Handlers with `params.id` and a body schema.
macro_rules! with_id_body {
    ($name:ident, $op:literal, $scope:literal, $min:literal, $max:literal, $check:path) => {
        pub(crate) async fn $name(h: Host, Path(id): Path<String>, bytes: Bytes) -> Response {
            if !v::id(&id, $min, $max) || body_of(&bytes, $check).is_none() {
                return invalid();
            }
            handed_over(&h, $op, $scope).await
        }
    };
}

/// Handlers with a query schema only.
macro_rules! with_query {
    ($name:ident, $op:literal, $scope:literal, $check:path) => {
        pub(crate) async fn $name(h: Host, RawQuery(q): RawQuery) -> Response {
            if query_of(q.as_deref(), $check).is_none() {
                return invalid();
            }
            handed_over(&h, $op, $scope).await
        }
    };
}

/// Handlers without input.
macro_rules! bare {
    ($name:ident, $op:literal, $scope:literal) => {
        pub(crate) async fn $name(h: Host) -> Response {
            handed_over(&h, $op, $scope).await
        }
    };
}

// ── Connections: routes/plugin_host/connections.rs.
pub(crate) use super::connections::{connections, connections_get};

// ── Whoami ──

pub(crate) async fn whoami(h: Host) -> Response {
    run(&h, "whoami", None, false, |a: Authorized| async move {
        Ok(Out::ok(json!({
            "plugin": a.grant.plugin,
            "tool": a.grant.tool,
            "scopes": a.grant.scopes,
            "workspace": if a.principal.is_shared() { "space" } else { "personal" },
            "expiresAt": iso(a.grant.expires_at),
        })))
    })
    .await
}

// ── Notes: routes/plugin_host/notes.rs.
pub(crate) use super::notes::{notes_create, notes_list};

// ── Tasks: routes/plugin_host/tasks.rs.
pub(crate) use super::tasks::{tasks_create, tasks_list};

// ── Documents: routes/plugin_host/documents.rs.
pub(crate) use super::documents::{documents_create, documents_read, documents_update};

// ── Agent runs (host-agent.ts): not native here yet.
with_body!(agent_start, "agent.start", "agent:run", v::agent_start);
by_id!(agent_read, "agent.read", "agent:run", 0, 64);
by_id!(agent_cancel, "agent.cancel", "agent:run", 0, 64);

// ── Collector (host-collector.ts): not native here yet.
bare!(collector_environments, "collector.options", "repos:collect");
bare!(
    collector_repositories,
    "collector.repositories",
    "repos:collect"
);
// `body: t.Unknown()`: anything passes the schema.
bare!(collector_start, "collector.start", "repos:collect");
by_id!(collector_read, "collector.read", "repos:collect", 0, 64);
by_id!(collector_cancel, "collector.cancel", "repos:collect", 0, 64);

// ── Web read, model completion: not native here yet.
with_body!(web_read, "web.read", "web:read", v::web_read);
// Model completion: routes/plugin_host/model.rs.
pub(crate) use super::model::model_complete;

// ── Store ──

const STORE_MARKER: &str = "/plugin-host/store/";

fn store_scope(a: &Authorized) -> StoreScope<'_> {
    StoreScope {
        pkg: &a.grant.plugin,
        user_id: &a.grant.user_id,
        workspace_id: a.principal.is_shared().then(|| a.principal.workspace_id()),
    }
}

/// `noteStoreRead`: what a store answer handed over raises the call to.
async fn note_store_read(a: &Authorized, level: u8) -> Result<(), Failure> {
    if level <= 1 {
        return Ok(());
    }
    raise_session_level(&a.db, a.grant.session_id.as_deref(), level).await;
    note_host_read(&a.db, &a.grant, level).await
}

/// `storeWriteLimited`.
fn store_write_limited(a: &Authorized) -> Option<Out> {
    let after = super::store_write_limit(&a.grant.plugin, &a.grant.user_id).err()?;
    let mut out = Out::refuse(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many store writes",
        "rate_limited",
    );
    out.retry_after = Some(after);
    Some(out)
}

pub(crate) async fn store_list(h: Host, RawQuery(q): RawQuery) -> Response {
    let Some(q) = query_of(q.as_deref(), v::store_query) else {
        return invalid();
    };
    run(&h, "store.list", Some("store:read"), true, |a| async move {
        let limit = q
            .get("limit")
            .and_then(Value::as_str)
            .map(|l| crate::routes::notifications::js_parse_int(l).unwrap_or(f64::NAN));
        let prefix = q.get("prefix").and_then(Value::as_str);
        match store::list(
            &a.db,
            &store_scope(&a),
            prefix,
            limit,
            a.grant.max_protection,
        )
        .await?
        {
            Ok((body, level)) => {
                note_store_read(&a, level).await?;
                Ok(Out::ok(body))
            }
            Err(out) => Ok(out),
        }
    })
    .await
}

pub(crate) async fn store_get(h: Host, uri: Uri) -> Response {
    let key = store::key_from_path(uri.path(), STORE_MARKER);
    run(&h, "store.get", Some("store:read"), true, |a| async move {
        match store::get(&a.db, &store_scope(&a), &key, a.grant.max_protection).await? {
            Ok((value, version, level)) => {
                note_store_read(&a, level).await?;
                Ok(Out::ok(json!({ "value": value, "version": version })))
            }
            Err(out) => Ok(out),
        }
    })
    .await
}

pub(crate) async fn store_put(h: Host, uri: Uri, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::store_put) else {
        return invalid();
    };
    let key = store::key_from_path(uri.path(), STORE_MARKER);
    run(&h, "store.put", Some("store:write"), true, |a| async move {
        if let Some(limited) = store_write_limited(&a) {
            return Ok(limited);
        }
        let (out, previous) = store::put(
            &a.db,
            &store_scope(&a),
            &key,
            &b,
            a.grant.read_level(),
            a.grant.max_protection,
        )
        .await?;
        if let Some(level) = previous {
            note_store_read(&a, level).await?;
        }
        Ok(out.map_or_else(|o| o, |version| Out::ok(json!({ "version": version }))))
    })
    .await
}

pub(crate) async fn store_delete(h: Host, uri: Uri) -> Response {
    let key = store::key_from_path(uri.path(), STORE_MARKER);
    run(
        &h,
        "store.delete",
        Some("store:write"),
        true,
        |a| async move {
            if let Some(limited) = store_write_limited(&a) {
                return Ok(limited);
            }
            match store::delete(&a.db, &store_scope(&a), &key, a.grant.max_protection).await? {
                Ok(level) => {
                    note_store_read(&a, level).await?;
                    Ok(Out::ok(json!({ "deleted": true })))
                }
                Err(out) => Ok(out),
            }
        },
    )
    .await
}

// ── Mail and calendar (host-mail.ts, host-calendar.ts): not native here yet.
bare!(mail_accounts, "mail.accounts", "mail:read");
with_query!(mail_list, "mail.list", "mail:read", v::mail_query);

pub(crate) async fn mail_read(h: Host, Path(id): Path<String>, RawQuery(q): RawQuery) -> Response {
    if !v::id(&id, 1, 1024) || query_of(q.as_deref(), v::mail_source_query).is_none() {
        return invalid();
    }
    handed_over(&h, "mail.read", "mail:read").await
}

with_body!(mail_draft, "mail.draft", "mail:draft", v::mail_compose);
with_id_body!(
    mail_draft_update,
    "mail.draft.update",
    "mail:draft",
    0,
    64,
    v::mail_draft_update
);
by_id!(mail_draft_send, "mail.draft.send", "mail:send", 0, 64);
with_body!(mail_send, "mail.send", "mail:send", v::mail_compose);
with_query!(
    calendar_list,
    "calendar.list",
    "calendar:read",
    v::calendar_query
);
with_body!(
    calendar_create,
    "calendar.create",
    "calendar:write",
    v::calendar_event
);
with_id_body!(
    calendar_update,
    "calendar.update",
    "calendar:write",
    1,
    1024,
    v::calendar_event
);

// ── Notify ──

pub(crate) async fn notify(h: Host, bytes: Bytes) -> Response {
    let Some(b) = body_of(&bytes, v::notify) else {
        return invalid();
    };
    run(&h, "notify", Some("notify"), false, |a| async move {
        // ponytail: stored only; the live push and channel delivery of
        // NotificationService.notify come with its native port (N1 67921d0e).
        sqlx::query(
            "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
             VALUES ($1::uuid, $2::uuid, 'plugin', $3, $4, $5::jsonb) ON CONFLICT DO NOTHING",
        )
        .bind(&a.grant.user_id)
        .bind(a.principal.workspace_id())
        .bind(b.get("title").and_then(Value::as_str))
        .bind(b.get("body").and_then(Value::as_str))
        .bind(json!({ "plugin": a.grant.plugin, "tool": a.grant.tool }).to_string())
        .execute(&a.db)
        .await?;
        Ok(Out::ok(json!({ "ok": true })))
    })
    .await
}
