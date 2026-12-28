#![allow(clippy::unwrap_used, clippy::expect_used)] // tests: a panic fails the test

//! The tasks, documents, notes, model and connections families against
//! Postgres: a success and the refusals of each, personal and in a space.

use axum::http::StatusCode;
use octipus_tools::egress_proxy::{EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::tests::{USER, WS, app, grant, seed, send, start_pg_as};
use super::{mint_host_token, now_ms};

const OTHER: &str = "7a000000-0000-4000-8000-000000000002";
const SPACE: &str = "7c000000-0000-4000-8000-000000000001";

const SCOPES: [&str; 9] = [
    "tasks:read",
    "tasks:write",
    "documents:read",
    "documents:write",
    "notes:read",
    "notes:write",
    "model:complete",
    "connections:read",
    "web:read",
];

async fn seed_more(pool: &PgPool, docs: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.documentsPath', '{docs}', 'string', 'workspace');
         UPDATE plugin_packages SET settings = '{{\"connection_grants\":\"{{\\\"gitlab\\\":[\\\"/api/v4/x\\\"]}}\"}}'::jsonb WHERE name = 'host-demo';
         INSERT INTO users (id, username, is_admin) VALUES ('{OTHER}', 'owner2', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{SPACE}', NULL, 'team', 'Team', 'team', false, 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{OTHER}', 'owner'), ('{SPACE}', '{USER}', 'viewer');"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// A token for `workspace` with every scope of these families.
fn headers(key: &str, workspace: &str, max: u8) -> Vec<(&'static str, String)> {
    let mut g = grant("host-demo", USER, &SCOPES);
    g.workspace_id = Some(workspace.into());
    g.max_protection = max;
    g.tool = "sync".into();
    let (token, _) = mint_host_token(g, 30_000, now_ms()).unwrap();
    vec![
        (HOST_API_EGRESS_HEADER, "host-demo".into()),
        (HOST_API_EGRESS_KEY_HEADER, key.into()),
        ("authorization", format!("Bearer {token}")),
    ]
}

async fn call(
    app: &axum::Router,
    h: &[(&'static str, String)],
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let (s, b, _) = send(app, method, path, body.as_ref(), &h, "10.9.4.1").await;
    (s, b)
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, every family
async fn families_against_postgres() {
    let (_pg, pool) = start_pg_as("plugin-host-families").await;
    seed(&pool).await;
    let docs = std::env::temp_dir().join(format!("octipus-host-docs-{}", std::process::id()));
    seed_more(&pool, docs.to_str().unwrap()).await;
    let app = app(pool.clone());
    let key = EgressKey::register("host-demo");
    let h = headers(key.key(), WS, 2);

    // ── tasks ──
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/tasks",
        Some(json!({
            "title": "Buy milk", "priority": 2, "dueAt": "2026-12-20", "category": "Shopping",
            "link": {"url": "https://x.de/a", "label": "src"},
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (&b["title"], &b["status"]),
        (&json!("Buy milk"), &json!("open"))
    );
    let task = b["id"].as_str().unwrap().to_owned();
    let (src, due): (String, String) = sqlx::query_as(
        "SELECT source_ref::text, to_char(due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI') FROM tasks WHERE id = $1::uuid",
    )
    .bind(&task)
    .fetch_one(&pool)
    .await
    .unwrap();
    let src: Value = serde_json::from_str(&src).unwrap();
    assert_eq!(
        src,
        json!({"plugin": "host-demo", "tool": "sync", "url": "https://x.de/a", "label": "src"})
    );
    assert_eq!(due, "2026-12-20 00:00");
    let audit: String = sqlx::query_scalar(
        "SELECT details::text FROM audit_log WHERE action = 'task_mutated' AND resource_id = $1",
    )
    .bind(&task)
    .fetch_one(&pool)
    .await
    .unwrap();
    let audit: Value = serde_json::from_str(&audit).unwrap();
    assert_eq!(
        audit["actor"],
        json!({"kind": "system", "id": "plugin:host-demo"})
    );
    assert_eq!(
        audit["change"],
        json!(["title", "notes", "priority", "dueAt", "category"])
    );
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/tasks",
        Some(json!({"title": "x", "dueAt": "garbage"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "dueAt is not a date", "code": "invalid"})
        )
    );
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/tasks",
        Some(json!({"title": "x", "link": {"url": "ftp://x"}})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "link.url is an http(s) URL", "code": "invalid"})
        )
    );
    sqlx::query(
        "INSERT INTO tasks (user_id, workspace_id, title, source, source_ref)
         VALUES ($1::uuid, $2::uuid, 'Secret', 'agent', '{\"protectionLevel\": 3}'::jsonb)",
    )
    .bind(USER)
    .bind(WS)
    .execute(&pool)
    .await
    .unwrap();
    let (s, b) = call(&app, &h, "GET", "/api/plugin-host/tasks", None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["withheld"], 1);
    assert_eq!(b["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(b["tasks"][0]["id"], task.as_str());
    assert_eq!(b["tasks"][0]["category"], "Shopping");
    let (s, b) = call(&app, &h, "GET", "/api/plugin-host/tasks?status=done", None).await;
    assert_eq!(
        (s, b),
        (StatusCode::OK, json!({"withheld": 0, "tasks": []}))
    );

    // ── documents ──
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/documents",
        Some(json!({"name": "Report.md", "content": "hello"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (&b["name"], &b["protectionLevel"], &b["size"]),
        (&json!("Report.md"), &json!(1), &json!(5))
    );
    let doc = b["id"].as_str().unwrap().to_owned();
    let dir = docs
        .join("users")
        .join(USER)
        .join("workspaces")
        .join(WS)
        .join("plugin-host-demo");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    let (s, b) = call(
        &app,
        &h,
        "GET",
        &format!("/api/plugin-host/documents/{doc}"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (&b["text"], &b["summary"], &b["mimeType"]),
        (&json!("hello"), &json!("hello"), &json!("text/markdown"))
    );
    let (s, b) = call(
        &app,
        &h,
        "PUT",
        &format!("/api/plugin-host/documents/{doc}"),
        Some(json!({"content": "bye!", "name": "Final"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!((&b["name"], &b["size"]), (&json!("Final.md"), &json!(4)));
    let other_doc: String = sqlx::query_scalar(
        "INSERT INTO documents (filename, original_name, mime_type, size, status, storage_path, user_id, workspace_id, protection_level, metadata)
         VALUES ('a.txt', 'a.txt', 'text/plain', 1, 'completed', '/nonexistent/a.txt', $1::uuid, $2::uuid, 1, '{}') RETURNING id::text",
    )
    .bind(USER)
    .bind(WS)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (s, b) = call(
        &app,
        &h,
        "PUT",
        &format!("/api/plugin-host/documents/{other_doc}"),
        Some(json!({"content": "x"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_created_by_plugin"))
    );
    sqlx::query("UPDATE documents SET protection_level = 3 WHERE id = $1::uuid")
        .bind(&doc)
        .execute(&pool)
        .await
        .unwrap();
    let (s, b) = call(
        &app,
        &h,
        "GET",
        &format!("/api/plugin-host/documents/{doc}"),
        None,
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "The document is at protection level 3; this package may see up to 2", "code": "protection_level"})
        )
    );
    let (s, b) = call(
        &app,
        &h,
        "GET",
        "/api/plugin-host/documents/7d000000-0000-4000-8000-000000000009",
        None,
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Document not found", "code": "not_found"})
        )
    );
    let audit: String = sqlx::query_scalar(
        "SELECT details::text FROM audit_log WHERE resource_type = 'plugin_host' AND details->>'op' = 'documents.update' AND (details->>'status')::int = 403",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let audit: Value = serde_json::from_str(&audit).unwrap();
    assert_eq!(audit["documentId"], other_doc.as_str());
    assert_eq!(audit["code"], "not_created_by_plugin");

    // ── notes: a new note's to-do markers come off their lines ──
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/notes",
        Some(json!({"title": "Todos", "body": "- [ ] milk ^todo-abc12345\n"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let body: String = sqlx::query_scalar("SELECT body FROM notes WHERE id = $1::uuid")
        .bind(b["id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!body.contains("^todo-"), "{body}");

    // ── model: no lane bound, then the daily plugin allowance ──
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "hi"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::CONFLICT,
            json!({"error": "No model is bound to the \"everyday\" lane; bind one on the Topics page", "code": "no_model"})
        )
    );
    sqlx::query(
        "INSERT INTO cost_log (user_id, model_name, input_tokens, output_tokens, total_cost, request_type)
         VALUES ($1::uuid, 'm', 9999000, 0, 0, 'plugin:other')",
    )
    .bind(USER)
    .execute(&pool)
    .await
    .unwrap();
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/model/complete",
        Some(json!({"prompt": "hi"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("token_cap")),
        "{b}"
    );
    assert!(
        b["error"]
            .as_str()
            .unwrap()
            .starts_with("Today's plugin model allowance is used up (9999000 of 10000000 tokens)")
    );

    // ── connections: an ungranted pair ──
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/connections/get",
        Some(json!({"connection": "gitlab", "path": "/api/v4/y"})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Connection/path is not approved in this plugin’s connection_grants setting", "code": "connection_not_approved", "status": 403})
        )
    );

    // ── in a space, as a viewer: reads, and the role refuses writes ──
    let sp = headers(key.key(), SPACE, 2);
    let (s, b) = call(&app, &sp, "GET", "/api/plugin-host/tasks", None).await;
    assert_eq!(
        (s, b),
        (StatusCode::OK, json!({"withheld": 0, "tasks": []}))
    );
    let (s, b) = call(&app, &sp, "GET", "/api/plugin-host/notes", None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"notes": []})));
    for (path, body) in [
        ("/api/plugin-host/tasks", json!({"title": "t"})),
        (
            "/api/plugin-host/documents",
            json!({"name": "n", "content": "c"}),
        ),
        ("/api/plugin-host/notes", json!({"title": "n"})),
    ] {
        let (s, b) = call(&app, &sp, "POST", path, Some(body)).await;
        assert_eq!(
            (s, b["code"].as_str()),
            (StatusCode::FORBIDDEN, Some("forbidden_role")),
            "{path}: {b}"
        );
    }
    let (s, b) = call(&app, &sp, "GET", "/api/plugin-host/connections", None).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Connections require a personal workspace at protection level 1", "code": "connection_context"})
        )
    );
    // The space's own rows, written by its owner, are read.
    sqlx::query("UPDATE workspace_members SET role = 'editor' WHERE user_id = $1::uuid")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    let (s, b) = call(
        &app,
        &sp,
        "POST",
        "/api/plugin-host/notes",
        Some(json!({"title": "Team note", "tags": ["t"]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(&app, &sp, "GET", "/api/plugin-host/notes?tag=t", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(b["notes"][0]["title"], "Team note");
    let (s, b) = call(
        &app,
        &sp,
        "POST",
        "/api/plugin-host/tasks",
        Some(json!({"title": "Team task"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let ws: String = sqlx::query_scalar("SELECT workspace_id::text FROM tasks WHERE id = $1::uuid")
        .bind(b["id"].as_str().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(ws, SPACE);

    // Reading above level 1 refuses task writes (launderingRefusal), audited with its code.
    super::record_read_level(&pool, "host-demo", USER, 2)
        .await
        .unwrap();
    let (s, b) = call(
        &app,
        &h,
        "POST",
        "/api/plugin-host/tasks",
        Some(json!({"title": "Leak"})),
    )
    .await;
    assert_eq!(
        (s, b["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("read_level"))
    );

    let _ = std::fs::remove_dir_all(&docs);
}

/// A document a package saves is indexed at its level: a remote embedder gets
/// a public one and not a confidential one, which is saved all the same.
#[tokio::test]
async fn a_packages_document_is_indexed_at_its_level() {
    let (_pg, pool) = start_pg_as("plugin-host-levels").await;
    seed(&pool).await;
    let docs = tempfile::tempdir().unwrap();
    seed_more(&pool, docs.path().to_str().unwrap()).await;
    let models = crate::protection_policy::pg_tests::Models::install(&pool).await;
    let state = std::sync::Arc::new(crate::AppState::new(None, None).unwrap().with_native(
        crate::pipeline::Native::new(pool.clone(), octipus_core::config::Env::new()),
    ));
    crate::note_embed::bind(&state);
    let app = app(pool.clone());
    let key = EgressKey::register("host-demo");
    let h = headers(key.key(), WS, 4);
    for (marker, level) in [("PLUGIN-SHUT", 3), ("PLUGIN-OPEN", 1)] {
        let body =
            json!({"name": marker, "content": format!("{marker} text"), "protectionLevel": level});
        let (s, b) = call(&app, &h, "POST", "/api/plugin-host/documents", Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }
    for _ in 0..100 {
        if !models.readers("PLUGIN-OPEN").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let read = |marker: &str| models.readers(marker).contains(&"embedder".to_owned());
    assert_eq!(["PLUGIN-OPEN", "PLUGIN-SHUT"].map(read), [true, false]);
}
