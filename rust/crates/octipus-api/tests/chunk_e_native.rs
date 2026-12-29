//! N1 chunk (e): `/api/digest/away`, `/api/heartbeat/me`, `/api/search`,
//! `/api/backups*` and `/api/logs/*` served by Rust
//! over real HTTP against a throwaway Postgres migrated with the repository's
//! SQL migrations. Needs Docker; the container carries
//! `octipus-rust-test=1` and is removed at the end of the test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";

async fn serve(pool: &PgPool) -> String {
    let state = AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        Env::from([("MODULES_ENABLED".to_owned(), "recall".to_owned())]),
    ));
    let app = router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    url
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO tasks (user_id, workspace_id, title, source) VALUES
           ('{ALICE}', '{WS_A}', 'From mail', 'email'), ('{ALICE}', '{WS_A}', 'Mine', 'user');
         INSERT INTO notifications (user_id, workspace_id, type, title, body, read)
           VALUES ('{ALICE}', '{WS_A}', 'info', 't', 'm', false);"
    )))
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("alice"))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn call(base: &str, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = reqwest::Client::new()
        .request(method.parse().unwrap(), format!("{base}{path}"))
        .bearer_auth("alice");
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
    let bytes = res.bytes().await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `/api/search`, then the admin-only backups and logs as a non-admin.
async fn search_backups_and_logs(base: &str) {
    // Search: the heartbeat hook by name, a too-short query, a missing `q`.
    let (st, found) = call(base, "GET", "/api/search?q=heart", None).await;
    assert_eq!(st, StatusCode::OK, "{found}");
    assert_eq!(found["results"][0]["type"], "hook");
    assert_eq!(found["results"][0]["title"], "Heartbeat");
    let (st, short) = call(base, "GET", "/api/search?q=%20h%20", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(short, json!({ "results": [] }));
    let (st, _) = call(base, "GET", "/api/search", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Backups: admins only; the id pattern is checked first.
    let (st, denied) = call(base, "GET", "/api/backups", None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(denied, json!({ "error": "Admin access required" }));
    let (st, _) = call(base, "POST", "/api/backups/nope/verify", Some(json!({}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Logs: admins only.
    for path in ["/api/logs/recent", "/api/logs/stats", "/api/logs/stream"] {
        let (st, denied) = call(base, "GET", path, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(denied, json!({ "error": "Admin access required" }));
    }
}

/// Time saved: a triaged mail, a saved draft and an exported document of a
/// personal session; a surfaced mail, a call that did not run and a note count
/// for nothing. The rows are removed: later checks read the same mail.
async fn time_saved(pool: &PgPool, base: &str) {
    let session = "99999999-9999-4999-8999-999999999999";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO sessions (id, user_id, channel_type, channel_id)
           VALUES ('{session}', '{ALICE}', 'web', 'x');
         INSERT INTO email_handled (user_id, provider, message_id, status, handled_at)
           VALUES ('{ALICE}', 'imap', 'm1', 'handled', now()), ('{ALICE}', 'imap', 'm2', 'surfaced', NULL);
         INSERT INTO tool_actions (id, user_id, session_id, agent_id, tool_id, tool_name, argument_hash, status, finished_at)
           SELECT gen_random_uuid(), '{ALICE}', '{session}', 'a', split_part(n, '__', 1), n, 'h', s, now()
             FROM (VALUES ('mail__save_mail_draft', 'completed'), ('documents__export_document', 'completed'),
                          ('mail__save_mail_draft', 'not_executed'), ('notes__write_note', 'completed')) v(n, s);"
    )))
    .execute(pool)
    .await
    .unwrap();
    let (_, digest) = call(base, "GET", "/api/digest/away", None).await;
    assert_eq!(
        digest["saved"],
        json!({ "minutes": 27, "mail": 1, "drafts": 1, "documents": 1 })
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DELETE FROM email_handled WHERE user_id = '{ALICE}';
         DELETE FROM sessions WHERE id = '{session}';"
    )))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn chunk_e_routes_stay_native() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let base = serve(&pool).await;

    // Digest: the agent-made to-do and the unread notification of the window.
    let (st, dg) = call(&base, "GET", "/api/digest/away", None).await;
    assert_eq!(st, StatusCode::OK, "{dg}");
    assert_eq!(dg["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(dg["tasks"][0]["title"], "From mail");
    assert_eq!(dg["unreadNotifications"], 1);
    assert_eq!(dg["empty"], false);
    assert!(dg.get("saved").is_none(), "nothing done yet: {dg}");
    time_saved(&pool, &base).await;
    assert!(
        dg["text"]
            .as_str()
            .unwrap()
            .contains("**New to-dos for you — 1** (from email)\n- From mail")
    );
    let (st, err) = call(&base, "GET", "/api/digest/away?since=nope", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        err["error"],
        "Invalid since \"nope\" — expected an ISO 8601 timestamp"
    );
    // A `since` in the future clamps to now: nothing in the window.
    let (st, dg) = call(&base, "GET", "/api/digest/away?since=2999-01-01", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dg["empty"], true);

    // Heartbeat: off by default, then on with an own interval and the inbox watch.
    let (st, hb) = call(&base, "GET", "/api/heartbeat/me", None).await;
    assert_eq!(st, StatusCode::OK, "{hb}");
    assert_eq!(hb["enabled"], false);
    assert_eq!(hb["intervalMinutes"], Value::Null);
    assert_eq!(hb["mailbox"], Value::Null);
    assert_eq!(hb["recentEmail"], json!([]));
    assert!(
        hb["server"]
            .as_object()
            .unwrap()
            .contains_key("maxRunsPerDay")
    );
    let (st, pr) = call(
        &base,
        "PUT",
        "/api/heartbeat/me",
        Some(json!({ "enabled": true, "intervalMinutes": 30, "watchEmail": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{pr}");
    assert_eq!(pr["enabled"], true);
    assert_eq!(pr["intervalMinutes"], 30);
    assert_eq!(pr["watchEmail"], true);
    assert!(pr["watchEmailSince"].is_string());
    let (st, pr) = call(
        &base,
        "PUT",
        "/api/heartbeat/me",
        Some(json!({ "intervalMinutes": null })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pr["intervalMinutes"], Value::Null);
    let (st, pr) = call(
        &base,
        "PUT",
        "/api/heartbeat/me",
        Some(json!({ "intervalMinutes": 3 })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        pr["error"],
        "intervalMinutes must be a whole number from 5 to 1440"
    );
    let (st, _) = call(
        &base,
        "PUT",
        "/api/heartbeat/me",
        Some(json!({ "enabled": "yes" })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM hooks WHERE trigger = 'heartbeat'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    search_backups_and_logs(&base).await;

    let offline = serve(&pool).await;
    search_backups_and_logs(&offline).await;
    let (status, digest) = call(&offline, "GET", "/api/digest/away", None).await;
    assert_eq!(status, StatusCode::OK, "{digest}");
    assert_eq!(digest["tasks"][0]["title"], "From mail");
    let (status, heartbeat) = call(&offline, "GET", "/api/heartbeat/me", None).await;
    assert_eq!(status, StatusCode::OK, "{heartbeat}");
    assert_eq!(heartbeat["enabled"], true);
    context_hook_measurements(&pool, &offline).await;
    remote_space_permissions(&offline).await;
    drop(pg);
}

#[allow(clippy::similar_names)]
async fn context_hook_measurements(pool: &PgPool, offline: &str) {
    sqlx::query(
        "INSERT INTO context_turns (user_id, session_id, event, hooks, knowledge_tool_calls,
          used_items, outcome, finished_at)
         VALUES ($1::uuid, 's', 'turn_start', $2::jsonb, 1, 1, 'success', now()),
                ($1::uuid, 's', 'turn_start', '[]', NULL, NULL, 'cancelled', now())",
    )
    .bind(ALICE)
    .bind(
        json!([{
            "hook": "Knowledge recall", "id": "builtin:knowledge-recall", "kind": "recall",
            "status": "injected", "latencyMs": 17, "tokens": 31,
            "items": [{"title": "Notes", "score": 0.6, "qualifiedBy": ["similarity"]}],
        }])
        .to_string(),
    )
    .execute(pool)
    .await
    .unwrap();
    let (status, stats) = call(offline, "GET", "/api/context-hooks/stats?days=500", None).await;
    assert_eq!(status, StatusCode::OK, "{stats}");
    assert_eq!(stats["days"], 90);
    assert_eq!(stats["unanswered"], 1);
    assert_eq!(stats["used"], json!({ "n": 1, "of": 1 }));
    assert_eq!(stats["searchedAfterInjection"], json!({ "n": 1, "of": 1 }));
    assert_eq!(stats["byEvent"][0]["turns"], 1);
    assert_eq!(stats["byHook"][0]["avgTopScore"], 0.6);
    for path in ["/api/context-hooks/eval", "/api/context-hooks/eval/sweep"] {
        let (status, response) = call(
            offline,
            "POST",
            path,
            Some(json!({"cases": [{"question": "Recall the meeting"}]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {response}");
        assert_eq!(response["capability"], "embedding");
        let (status, _) = call(offline, "POST", path, Some(json!({"cases": []}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    }
}

async fn remote_space_permissions(offline: &str) {
    let foreign = "/api/remote-spaces/22222222-2222-4222-8222-222222222222";
    for path in [
        format!("{foreign}/tasks?status=open"),
        format!("{foreign}/notes/33333333-3333-4333-8333-333333333333"),
        format!("{foreign}/files/nested/readme.txt"),
    ] {
        let (status, body) = call(offline, "GET", &path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_eq!(body["code"], "not_found");
    }
    let body = Some(json!({"title":"Unowned space"}));
    let (status, response) = call(offline, "POST", &format!("{foreign}/tasks"), body).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
    assert_eq!(response["code"], "not_found");

    let link = format!(
        "https://peer.example/install/join/{}#octipus=abcdefghijklmnopqrstuvwxyz",
        "a".repeat(64)
    );
    let (status, preview) = call(
        offline,
        "POST",
        "/api/remote-spaces/join",
        Some(json!({"link":link})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["visiting"], false);
    assert_eq!(
        preview["preview"]["hostUrl"],
        "wss://peer.example/install/federation"
    );
    let (status, refusal) = call(
        offline,
        "POST",
        "/api/remote-spaces/join",
        Some(json!({"link":link,"confirm":true})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refusal}");
    assert_eq!(refusal["code"], "federation_off");
}
