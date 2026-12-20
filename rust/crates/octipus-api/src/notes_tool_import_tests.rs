//! `import_calendar_meetings` against Postgres and a fake Google Calendar
//! (KI #69): the Node reference is not involved.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::get;
use octipus_security::vault::VaultKeyRow;
use serde_json::{Map, Value, json};

use super::Notes;
use crate::AppState;
use crate::pipeline::Native;
use octipus_tools::ToolContext;

const USER: &str = "69696969-6969-4969-8969-696969696969";

/// Google lists the primary calendar with a meeting, an all-day entry and a
/// meeting whose note will have been written into.
async fn fake_google() -> String {
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let at = |h: u32| format!("{today}T{h:02}:00:00Z");
    let events = json!({ "items": [
        { "id": "ev-sync", "summary": "Roadmap sync", "start": { "dateTime": at(9) }, "end": { "dateTime": at(10) },
          "location": "Room 4", "description": "Agenda: Q1",
          "organizer": { "email": "lead@x.org" },
          "attendees": [{ "email": "ada@x.org", "displayName": "Ada Lovelace" }] },
        { "id": "ev-holiday", "summary": "Holiday", "start": { "date": today }, "end": { "date": today } },
        { "id": "ev-review", "summary": "Design review", "start": { "dateTime": at(14) }, "end": { "dateTime": at(15) } },
    ] });
    let app = axum::Router::new()
        .route(
            "/calendar/v3/users/me/calendarList",
            get(|| async {
                axum::Json(json!({ "items": [
                    { "id": "primary", "summary": "Me", "primary": true, "accessRole": "owner" }
                ] }))
            }),
        )
        .route(
            "/calendar/v3/calendars/primary/events",
            get(move || {
                let events = events.clone();
                async move { axum::Json(events) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    root
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calendar_import_writes_meeting_notes_and_keeps_written_ones() {
    let (_pg, _, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, 'importer')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    *crate::routes::calendar::TEST_ROOTS.lock().unwrap() =
        Some((fake_google().await, "http://127.0.0.1:1".into()));
    let env = HashMap::from([(
        "MASTER_KEY".to_owned(),
        "test-only-master-key-0123456789abcdef".to_owned(),
    )]);
    let native = Native::new(db.clone(), env);
    let keys = native.vault_keys().await.unwrap();
    let row = VaultKeyRow {
        scope: crate::routes::vault::infer_scope(USER),
        user_id: USER,
        workspace_id: None,
    };
    let ct = crate::routes::vault::sealed(&keys, row, "google-access", true).unwrap();
    sqlx::query(
        "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv,
           encryption_auth_tag, key_version, metadata)
         VALUES ($1, 'user', 'oauth_google', 'oauth_token', $2, $3, $4, $5, $6::jsonb)",
    )
    .bind(USER)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .bind(json!({ "oauthConfig": { "provider": "google", "isDefault": true } }).to_string())
    .execute(&db)
    .await
    .unwrap();
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(native));
    let notes = Notes::new(db.clone()).with_state(state);
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        root: true,
        ..ToolContext::default()
    };
    let import = || async {
        notes
            .run_async("import_calendar_meetings", &Map::new(), &ctx)
            .await
            .unwrap()
    };

    let first = import().await;
    assert_eq!(first["providers"], json!(["google"]), "{first}");
    assert_eq!(first["partial"], false);
    let titles = |v: &Value, k: &str| -> Vec<String> {
        v[k].as_array()
            .unwrap()
            .iter()
            .map(|e| {
                format!(
                    "{}:{}",
                    e["title"].as_str().unwrap(),
                    e["reason"].as_str().unwrap_or("")
                )
            })
            .collect()
    };
    assert_eq!(
        titles(&first, "imported"),
        ["Roadmap sync:", "Design review:"]
    );
    assert_eq!(titles(&first, "skipped"), ["Holiday:all-day entry"]);
    assert_eq!(first["imported"][0]["provider"], "google");
    assert_eq!(first["imported"][0]["created"], true);
    assert_eq!(first["imported"][0]["attendees"][0]["name"], "Ada Lovelace");

    let (body, frontmatter, tags): (String, String, Vec<String>) = sqlx::query_as(
        "SELECT body, frontmatter::text, tags FROM notes WHERE user_id = $1::uuid AND title = 'Roadmap sync'",
    )
    .bind(USER)
    .fetch_one(&db)
    .await
    .unwrap();
    for line in [
        "**Where:** Room 4",
        "**Organiser:** lead@x.org",
        "## From the invite",
        "Agenda: Q1",
        super::MEETING_PLACEHOLDER,
    ] {
        assert!(body.contains(line), "{line} in {body}");
    }
    let frontmatter: Value = serde_json::from_str(&frontmatter).unwrap();
    assert_eq!(frontmatter["externalId"], "ev-sync");
    assert_eq!(frontmatter["source"], "google");
    assert!(tags.contains(&"source/google".to_owned()), "{tags:?}");
    let ghost: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM knowledge_links WHERE user_id = $1::uuid AND link_type = 'attended'
           AND to_ref = 'ada-lovelace' AND to_id IS NULL",
    )
    .bind(USER)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        ghost, 1,
        "the attendee is a ghost edge until a profile exists"
    );

    sqlx::query("UPDATE notes SET body = 'We chose option B. Ada owns the follow-up.' WHERE title = 'Design review'")
        .execute(&db)
        .await
        .unwrap();
    let second = import().await;
    assert_eq!(titles(&second, "imported"), ["Roadmap sync:"]);
    assert_eq!(
        second["imported"][0]["created"], false,
        "a re-import updates the same note"
    );
    assert_eq!(
        titles(&second, "skipped"),
        [
            "Holiday:all-day entry",
            "Design review:note already has your own notes"
        ]
    );
    let kept: String = sqlx::query_scalar("SELECT body FROM notes WHERE title = 'Design review'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(kept, "We chose option B. Ada owns the follow-up.");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM notes WHERE user_id = $1::uuid")
        .bind(USER)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, 2);
}
