//! Cases and records in a shared space on a real Postgres (Docker, label
//! `octipus-rust-test=1`, removed on drop); the Node upstream is
//! `127.0.0.1:1`, so nothing reaches Node: member reads, editor writes,
//! viewer and archived refusals, guest bounds, links to every entity type
//! with module gating and pruning, and a form-encoded body.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::{get, post};
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::AppState;
use crate::pipeline::{Credential, Native, Principal, User, Workspace};
use crate::routes::{cases, records};

const OWN: &str = "11111111-1111-4111-8111-000000000001";
const VIEW: &str = "11111111-1111-4111-8111-000000000002";
const GUEST: &str = "11111111-1111-4111-8111-000000000003";
const P: &str = "22222222-2222-4222-8222-000000000001";
const S: &str = "22222222-2222-4222-8222-000000000002";
const ROOM: &str = "33333333-3333-4333-8333-000000000001";
const C: &str = "44444444-4444-4444-8444-000000000001";
const PC: &str = "44444444-4444-4444-8444-000000000002";
const K: &str = "55555555-5555-4555-8555-000000000001";
const D: &str = "55555555-5555-4555-8555-000000000002";
const NS: &str = "55555555-5555-4555-8555-000000000003";
const NP: &str = "55555555-5555-4555-8555-000000000004";
const AW: &str = "55555555-5555-4555-8555-000000000005";
const AP: &str = "55555555-5555-4555-8555-000000000006";
const TG: &str = "55555555-5555-4555-8555-000000000007";
const TX: &str = "55555555-5555-4555-8555-000000000008";
const MA: &str = "55555555-5555-4555-8555-000000000009";
const M: &str = "55555555-5555-4555-8555-00000000000a";
const RT: &str = "55555555-5555-4555-8555-00000000000b";
const R: &str = "55555555-5555-4555-8555-00000000000c";

fn principal(user: &str, ws: Option<(&str, bool)>) -> Principal {
    Principal {
        user: Some(User {
            id: user.into(),
            username: user[..8].into(),
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: Some(match ws {
            Some((role, archived)) => Workspace::Shared {
                id: S.into(),
                role: role.into(),
                archived,
            },
            None => Workspace::Personal { id: P.into() },
        }),
    }
}

async fn state(db: &PgPool, modules: &str) -> Arc<AppState> {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', $1, 'json', 'modules')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(modules)
    .execute(db)
    .await
    .unwrap();
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    )
}

fn app(state: &Arc<AppState>, p: Principal) -> Router {
    Router::new()
        .route("/api/cases", get(cases::list).post(cases::create))
        .route("/api/cases/linked", get(cases::linked))
        .route(
            "/api/cases/{id}",
            get(cases::get).patch(cases::update).delete(cases::delete),
        )
        .route("/api/cases/{id}/links", post(cases::link))
        .route(
            "/api/records",
            get(records::list_records).post(records::create_record),
        )
        .route(
            "/api/records/{id}",
            get(records::get_record).delete(records::delete_record),
        )
        .layer(axum::Extension(p))
        .with_state(Arc::clone(state))
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<(&str, &str)>) -> (u16, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some((ty, _)) = body {
        req = req.header("content-type", ty);
    }
    let req = req
        .body(Body::from(
            body.map(|(_, b)| b.to_owned()).unwrap_or_default(),
        ))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

const JSON: &str = "application/json";

async fn link(app: &Router, kind: &str, id: &str) -> (u16, Value) {
    let body = json!({ "entityType": kind, "entityId": id }).to_string();
    call(
        app,
        "POST",
        &format!("/api/cases/{C}/links"),
        Some((JSON, &body)),
    )
    .await
}

async fn seed(db: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO users (id, username, preferences) VALUES
             ('{OWN}', 'own', '{{}}'), ('{VIEW}', 'view', '{{}}'), ('{GUEST}', 'guest', '{{}}');
           INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind) VALUES
             ('{P}', '{OWN}', '{OWN}', 'default', 'Default', 'default', true, 'personal'),
             ('{S}', NULL, '{OWN}', 'team', 'Team', 'team', false, 'shared');
           INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
             ('{S}', '{OWN}', 'editor', NULL), ('{S}', '{VIEW}', 'viewer', NULL),
             ('{S}', '{GUEST}', 'guest', '{{"rooms":["{ROOM}"],"folders":["Shared"]}}');
           INSERT INTO cases (id, user_id, workspace_id, title) VALUES
             ('{C}', '{OWN}', '{S}', 'Space case'), ('{PC}', '{OWN}', '{P}', 'Own case');
           INSERT INTO contacts (id, user_id, workspace_id, name) VALUES ('{K}', '{OWN}', '{S}', 'Ann');
           INSERT INTO documents (id, user_id, workspace_id, filename, original_name, mime_type, size, storage_path, category)
             VALUES ('{D}', '{OWN}', '{S}', 'd.pdf', 'Deal.pdf', 'application/pdf', 1, '/nowhere/d.pdf', 'contract');
           INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256) VALUES
             ('{NS}', '{OWN}', '{S}', 'shared/plan', 'Plan', '', 'x'),
             ('{NP}', '{OWN}', '{S}', 'private/x', 'Secret', '', 'x');
           INSERT INTO artifacts (id, slug, created_by_agent_id, title, type, visibility, workspace_id, created_by_user_id) VALUES
             ('{AW}', 'aw', 'a', 'Board', 'html', 'workspace', '{S}', '{VIEW}'),
             ('{AP}', 'ap', 'a', 'Mine', 'html', 'private', '{S}', '{VIEW}');
           INSERT INTO tasks (id, user_id, workspace_id, title, source_ref) VALUES
             ('{TG}', '{OWN}', '{S}', 'From room', '{{"sessionId":"{ROOM}"}}'),
             ('{TX}', '{OWN}', '{S}', 'Elsewhere', NULL);
           INSERT INTO mail_accounts (id, user_id, workspace_id, label, address, protocol, incoming)
             VALUES ('{MA}', '{OWN}', '{S}', 'Team', 'team@example.org', 'imap', '{{"host":"127.0.0.1","port":1}}');
           INSERT INTO mail_messages (id, account_id, user_id, workspace_id, status, date, size, subject, from_address)
             VALUES ('{M}', '{MA}', '{OWN}', '{S}', 'received', now(), 1, '', '{{"name":null,"address":"a@example.org"}}');
           INSERT INTO record_types (id, user_id, workspace_id, key, name) VALUES ('{RT}', '{OWN}', '{S}', 'lead', 'Lead');
           INSERT INTO records (id, user_id, workspace_id, type_id, title, data) VALUES ('{R}', '{OWN}', '{S}', '{RT}', NULL, '{{}}');"#
    )))
    .execute(db)
    .await
    .unwrap();
}

async fn links_stored(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM case_links WHERE case_id = $1::uuid")
        .bind(C)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn space_cases_and_records_are_native() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let on = state(&db, r#"["business","mail","artifacts"]"#).await;
    let editor = app(&on, principal(OWN, Some(("editor", false))));
    let viewer = app(&on, principal(VIEW, Some(("viewer", false))));
    let guest = app(&on, principal(GUEST, Some(("guest", false))));
    let archived = app(&on, principal(OWN, Some(("editor", true))));
    let personal = app(&on, principal(OWN, None));

    // Editor links one entity of every type the space reaches.
    for (kind, id, label, detail) in [
        ("contact", K, "Ann", json!("person")),
        ("document", D, "Deal.pdf", json!("contract")),
        ("task", TX, "Elsewhere", json!("open")),
        ("note", NS, "Plan", json!("note")),
        ("artifact", AW, "Board", Value::Null),
        ("record", R, "Lead", json!("lead")),
        ("mail", M, "(no subject)", json!("a@example.org")),
    ] {
        let (status, body) = link(&editor, kind, id).await;
        assert_eq!(status, 200, "{kind}: {body}");
        assert_eq!(
            (&body["label"], &body["detail"]),
            (&json!(label), &detail),
            "{kind}"
        );
    }
    // Another member's private artifact is out of reach.
    assert_eq!(
        link(&editor, "artifact", AP).await,
        (400, json!({ "error": "artifact not found" }))
    );

    // Members read the space's case with every link resolved.
    let (status, body) = call(&viewer, "GET", &format!("/api/cases/{C}"), None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["links"].as_array().unwrap().len(), 7, "{body}");
    let (_, list) = call(&viewer, "GET", "/api/cases", None).await;
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].clone())
            .collect::<Vec<_>>(),
        [json!(C)]
    );

    // A viewer may not write; the reach is checked before the role.
    let forbidden = |b: &Value| b["code"] == "forbidden_role";
    let (status, body) = link(&viewer, "contact", K).await;
    assert!(status == 403 && forbidden(&body), "{status} {body}");
    let (status, body) = call(
        &viewer,
        "PATCH",
        &format!("/api/cases/{C}"),
        Some((JSON, r#"{"status":"done"}"#)),
    )
    .await;
    assert!(status == 403 && forbidden(&body), "{status} {body}");
    let (status, body) = call(
        &viewer,
        "POST",
        "/api/cases",
        Some((JSON, r#"{"title":"x"}"#)),
    )
    .await;
    assert!(status == 403 && forbidden(&body), "{status} {body}");
    let (status, _) = call(
        &viewer,
        "POST",
        "/api/records",
        Some((JSON, r#"{"type":"lead","data":{}}"#)),
    )
    .await;
    assert_eq!(status, 403);

    // An archived space reads only.
    assert_eq!(
        call(&archived, "GET", &format!("/api/cases/{C}"), None)
            .await
            .0,
        200
    );
    let (status, body) = call(
        &archived,
        "PATCH",
        &format!("/api/cases/{C}"),
        Some((JSON, r#"{"status":"done"}"#)),
    )
    .await;
    assert_eq!((status, &body["code"]), (409, &json!("archived")));
    assert_eq!(
        call(&archived, "DELETE", &format!("/api/records/{R}"), None)
            .await
            .0,
        409
    );

    // A guest reaches no case and no record; a link is refused by reach
    // (400) or, for what their rooms and folders hold, by role (403).
    assert_eq!(
        call(&guest, "GET", "/api/cases", None).await,
        (200, json!([]))
    );
    assert_eq!(
        call(&guest, "GET", &format!("/api/cases/{C}"), None)
            .await
            .0,
        404
    );
    assert_eq!(
        call(&guest, "GET", "/api/records", None).await,
        (200, json!([]))
    );
    assert_eq!(
        call(
            &guest,
            "GET",
            &format!("/api/cases/linked?entityType=task&entityId={TG}"),
            None
        )
        .await,
        (200, json!([]))
    );
    for (kind, id, reached) in [
        ("task", TG, true),
        ("task", TX, false),
        ("note", NS, true),
        ("note", NP, false),
        ("contact", K, false),
        ("artifact", AW, false),
    ] {
        let (status, body) = link(&guest, kind, id).await;
        if reached {
            assert!(
                status == 403 && forbidden(&body),
                "{kind} {id}: {status} {body}"
            );
        } else {
            assert_eq!(
                (status, body),
                (400, json!({ "error": format!("{kind} not found") })),
                "{kind} {id}"
            );
        }
    }

    // The personal door sees only personal cases.
    let (_, list) = call(&personal, "GET", "/api/cases", None).await;
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].clone())
            .collect::<Vec<_>>(),
        [json!(PC)]
    );
    assert_eq!(
        call(&personal, "GET", &format!("/api/cases/{C}"), None)
            .await
            .0,
        404
    );

    // A space assignee is a member who is not a guest.
    let (status, body) = call(
        &editor,
        "POST",
        "/api/cases",
        Some((
            JSON,
            &json!({ "title": "t", "assigneeUserId": GUEST }).to_string(),
        )),
    )
    .await;
    assert_eq!(
        (status, &body["code"]),
        (400, &json!("invalid_input")),
        "{body}"
    );
    let (status, body) = call(
        &editor,
        "POST",
        "/api/cases",
        Some((
            JSON,
            &json!({ "title": "t", "assigneeUserId": VIEW }).to_string(),
        )),
    )
    .await;
    assert_eq!(
        (status, &body["workspaceId"], &body["userId"]),
        (200, &json!(S), &json!(OWN)),
        "{body}"
    );

    // A form-encoded body is read as Node's parseBody reads it.
    let (status, body) = call(
        &editor,
        "PATCH",
        &format!("/api/cases/{C}"),
        Some(("application/x-www-form-urlencoded", "summary=from+a+form")),
    )
    .await;
    assert_eq!(
        (status, &body["summary"]),
        (200, &json!("from a form")),
        "{body}"
    );

    // Records: members read, editors write into the space, cases come along.
    let (status, body) = call(
        &editor,
        "POST",
        "/api/records",
        Some((JSON, r#"{"type":"lead","data":{}}"#)),
    )
    .await;
    assert_eq!((status, &body["workspaceId"]), (200, &json!(S)), "{body}");
    let (status, body) = call(&viewer, "GET", &format!("/api/records/{R}"), None).await;
    assert_eq!(
        (status, &body["cases"][0]["id"]),
        (200, &json!(C)),
        "{body}"
    );

    // Modules off: their links are hidden, not pruned, and cannot be made.
    let off = state(&db, "[]").await;
    let editor_off = app(&off, principal(OWN, Some(("editor", false))));
    let (_, body) = call(&editor_off, "GET", &format!("/api/cases/{C}"), None).await;
    let mut kinds: Vec<&str> = body["links"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["entityType"].as_str().unwrap())
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["document", "note", "task"]);
    assert_eq!(links_stored(&db).await, 7);
    assert_eq!(
        link(&editor_off, "mail", M).await,
        (400, json!({ "error": "Unknown entity type: mail" }))
    );
    assert_eq!(
        call(
            &editor_off,
            "GET",
            &format!("/api/cases/linked?entityType=contact&entityId={K}"),
            None
        )
        .await,
        (200, json!([]))
    );

    // A link whose entity row is gone is pruned on read.
    sqlx::query("DELETE FROM documents WHERE id = $1::uuid")
        .bind(D)
        .execute(&db)
        .await
        .unwrap();
    let (_, body) = call(&editor, "GET", &format!("/api/cases/{C}"), None).await;
    assert_eq!(body["links"].as_array().unwrap().len(), 6, "{body}");
    assert_eq!(links_stored(&db).await, 6);
}

/// `documents.user_id` is text, unlike every other linkable table's.
#[tokio::test]
async fn a_personal_case_takes_a_document() {
    let (container, _url, db) = common::start_pg().await;
    seed(&db).await;
    let mine = "55555555-5555-4555-8555-0000000000d1";
    let theirs = "55555555-5555-4555-8555-0000000000d2";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO documents (id, user_id, workspace_id, filename, original_name, mime_type, size, storage_path) VALUES
           ('{mine}', '{OWN}', '{P}', 'm.pdf', 'Mine.pdf', 'application/pdf', 1, '/nowhere/m.pdf'),
           ('{theirs}', '{VIEW}', NULL, 't.pdf', 'Theirs.pdf', 'application/pdf', 1, '/nowhere/t.pdf')"
    )))
    .execute(&db)
    .await
    .unwrap();
    let app = app(&state(&db, "[]").await, principal(OWN, None));
    let add = async |id: &str| {
        let body = json!({ "entityType": "document", "entityId": id }).to_string();
        call(
            &app,
            "POST",
            &format!("/api/cases/{PC}/links"),
            Some((JSON, &body)),
        )
        .await
    };
    let (status, body) = add(mine).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = add(theirs).await;
    assert_eq!(
        (status, &body["error"]),
        (400, &json!("document not found"))
    );
    let (_, case) = call(&app, "GET", &format!("/api/cases/{PC}"), None).await;
    assert!(case.to_string().contains("Mine.pdf"), "{case}");
    db.close().await;
    drop(container);
}
