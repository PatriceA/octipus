//! The dark `pipelines` route group (3j-3b-6b) against a throwaway Postgres
//! migrated with the repository's SQL migrations: plan edits mirrored into
//! the session's work plan, lane overrides in the run log, a stop's
//! interruption record, and the requests that stay with Node's walker. Byte
//! parity with Node is the conformance scenario `artifacts-recording`
//! (docs/handoffs/21e44c50.md). Needs Docker; the container carries
//! `octipus-rust-test=1` and is removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const WS_B: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SESSION: &str = "bbbbbbbb-0000-4000-8000-00000000000a";
const PAUSED: &str = "cccccccc-0000-4000-8000-000000000001";
const RUNNING: &str = "cccccccc-0000-4000-8000-000000000002";

fn app(pool: &PgPool) -> Router {
    // The upstream is closed: a request handed to Node answers 502.
    let state = AppState::new(None, None)
        .unwrap()
        .with_dark_groups(vec!["pipelines".into()])
        .with_native(Native::new(pool.clone(), Env::default()));
    router(Arc::new(state))
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = match body {
        Some(b) => {
            let text = b.to_string();
            req = req
                .header("content-type", "application/json")
                .header("content-length", text.len());
            Body::from(text)
        }
        None => Body::empty(),
    };
    let mut req = req.body(body).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn session(pool: &PgPool, token: &str, user: &str) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
           VALUES ('{SESSION}', '{ALICE}', '{WS_A}', 'api', 'api');
         INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, description, status, current_node_key)
           VALUES ('{PAUSED}', 'root', '{SESSION}', '{ALICE}', '{WS_A}', 'Paused run', 'general', 'Seeded', 'paused', 'n2'),
                  ('{RUNNING}', 'root', '{SESSION}', '{ALICE}', '{WS_A}', 'Live run', 'general', NULL, 'running', NULL);
         INSERT INTO pipeline_checkpoints (pipeline_id, node_key, state)
           VALUES ('{PAUSED}', 'n1', '{{\"previousOutput\":\"first\",\"visits\":{{\"n1\":1}}}}');"
    )))
    .execute(pool)
    .await
    .unwrap();
    session(pool, "alice", ALICE).await;
    session(pool, "bob", BOB).await;
}

async fn work_plan_revision(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE((metadata->'workPlan'->>'revision')::bigint, 0) FROM sessions WHERE id = $1::uuid",
    )
    .bind(SESSION)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: plan edits, lanes, checkpoints, stop, hand-over.
async fn dark_pipelines_mirror_effects_and_answer_stops_natively() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let p = format!("/api/pipelines/{PAUSED}");

    // Plan items: added with trimmed acceptance, mirrored into the work plan.
    let (st, body) = call(
        &app,
        "POST",
        &format!("{p}/plan"),
        "alice",
        Some(json!({ "items": [{ "title": "One", "acceptance": ["  ok  ", ""] }, { "title": "Two" }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let added = body["added"].as_array().unwrap();
    assert_eq!(added[0]["acceptance"], json!(["ok"]));
    assert_eq!(added[1]["ordinal"], json!(1));
    let (one, two) = (
        added[0]["id"].as_str().unwrap().to_owned(),
        added[1]["id"].as_str().unwrap().to_owned(),
    );
    assert_eq!(work_plan_revision(&pool).await, 1);

    // Bob does not see Alice's run (404 since known issue #10).
    let (st, body) = call(&app, "GET", &p, "bob", None).await;
    assert_eq!(
        (st, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Pipeline not found" })
        )
    );

    // Lane override: normalized touches, recorded in the run log.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{p}/plan/{two}"),
        "alice",
        Some(json!({ "touches": ["src/a/**", " src/a/** "], "dependsOn": [one], "parallel": "serial" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["item"]["touches"], json!(["src/a/**"]));
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{p}/plan/{one}"),
        "alice",
        Some(json!({ "dependsOn": [two] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("dependsOn cycle:"),
        "{body}"
    );
    let lane: Value = sqlx::query_scalar::<_, String>(
        "SELECT payload::text FROM run_events WHERE subject = 'plan_item' AND run_id = $1::uuid",
    )
    .bind(SESSION)
    .fetch_one(&pool)
    .await
    .map(|t| serde_json::from_str(&t).unwrap())
    .unwrap();
    assert_eq!(lane["decision"], "user_override");
    assert_eq!(lane["parallel"], "serial");
    // #24 (accepted deviation from Node): a lane-only edit leaves the
    // projected plan unchanged, so the revision stays.
    assert_eq!(work_plan_revision(&pool).await, 1);

    // A running pipeline's state is not editable; a paused one's is.
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("/api/pipelines/{RUNNING}/checkpoints/1"),
        "alice",
        Some(json!({ "previousOutput": "x" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (_, cps) = call(&app, "GET", &format!("{p}/checkpoints"), "alice", None).await;
    let seq = cps["checkpoints"][0]["seq"].as_i64().unwrap();
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{p}/checkpoints/{seq}"),
        "alice",
        Some(json!({ "previousOutput": "edited" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["checkpoint"]["state"],
        json!({ "previousOutput": "edited", "visits": { "n1": 1 } })
    );

    // Pause of a paused run is a no-op; stop records the interruption. No
    // item is running, so the projection is unchanged and (#24) the work
    // plan keeps its revision.
    let (_, body) = call(&app, "POST", &format!("{p}/pause"), "alice", None).await;
    assert_eq!(body["pausing"], json!(false));
    let (st, body) = call(&app, "POST", &format!("{p}/stop"), "alice", None).await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "stopped": true })));
    let (_, body) = call(&app, "GET", &p, "alice", None).await;
    let pipeline = &body["pipeline"];
    assert_eq!(pipeline["status"], "stopped");
    assert_eq!(
        pipeline["metadata"]["interruption"]["event"],
        "http_pipeline_stop"
    );
    assert_eq!(
        pipeline["metadata"]["interruption"]["checkpoint"]["nodeKey"],
        "n2"
    );
    assert_eq!(body["budget"]["pool"], json!(10_000_000));
    assert_eq!(work_plan_revision(&pool).await, 1);

    // A live run's stop is answered here.
    let (st, body) = call(
        &app,
        "POST",
        &format!("/api/pipelines/{RUNNING}/stop"),
        "alice",
        None,
    )
    .await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "stopped": true })));
    // Refusals before that point are answered here.
    let (st, body) = call(
        &app,
        "POST",
        &format!("{p}/resume"),
        "alice",
        Some(json!({ "fromSeq": 999_999 })),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Checkpoint not found" })
        )
    );
    let (st, body) = call(
        &app,
        "POST",
        "/api/pipelines",
        "alice",
        Some(json!({ "templateName": "none", "description": "x" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "Unknown pipeline template \"none\"");

    // A recipe update without a description keeps the stored one (Drizzle skips undefined).
    let (st, t) = call(
        &app,
        "POST",
        "/api/pipelines/templates",
        "alice",
        Some(json!({ "name": "R", "description": "kept", "steps": [{ "name": "S", "topic": "general" }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{t}");
    let (st, body) = call(
        &app,
        "PUT",
        &format!(
            "/api/pipelines/templates/{}",
            t["id"].as_str().unwrap_or_default()
        ),
        "alice",
        Some(json!({ "name": "R2", "steps": [{ "name": "S2", "topic": "research" }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["name"], &body["description"]),
        (&json!("R2"), &json!("kept"))
    );
}

#[tokio::test]
async fn settings_boundaries_reject_without_writes_and_record_valid_overrides() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let repo = tempfile::tempdir().unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.additionalPaths', $1, 'json', 'workspace')")
        .bind(json!([repo.path()]).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool);
    let uri = format!("/api/pipelines/{PAUSED}/settings");
    let initial: i32 =
        sqlx::query_scalar("SELECT max_parallel_items FROM pipelines WHERE id = $1::uuid")
            .bind(PAUSED)
            .fetch_one(&pool)
            .await
            .unwrap();
    for value in [
        json!(0),
        json!(33),
        json!(-1),
        json!(1.5),
        json!("2"),
        Value::Null,
    ] {
        let (st, body) = call(
            &app,
            "PATCH",
            &uri,
            "alice",
            Some(json!({"maxParallelItems": value})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{value}: {body}");
    }
    let stored: i32 =
        sqlx::query_scalar("SELECT max_parallel_items FROM pipelines WHERE id = $1::uuid")
            .bind(PAUSED)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, initial);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM run_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "invalid settings must not emit override events");
    // #32: lanes need the run's repository; raising the count names it.
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo.path())
        .status()
        .unwrap();
    assert!(init.success());
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(coalesce(metadata, '{}'::jsonb), '{repoPath}', to_jsonb($2::text)) WHERE id = $1::uuid",
    )
    .bind(PAUSED)
    .bind(repo.path().to_str().unwrap())
    .execute(&pool)
    .await
    .unwrap();
    for max in [1, 32] {
        let (st, body) = call(
            &app,
            "PATCH",
            &uri,
            "alice",
            Some(json!({"maxParallelItems": max})),
        )
        .await;
        assert_eq!(
            (st, body),
            (StatusCode::OK, json!({"maxParallelItems": max}))
        );
    }
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT payload::text FROM run_events WHERE subject = 'pipeline' ORDER BY seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(events.len(), 2);
    let last: Value = serde_json::from_str(&events[1]).unwrap();
    assert_eq!(last["previous"], 1);
    assert_eq!(last["maxParallelItems"], 32);
    assert_eq!(last["by"], ALICE);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Exercise the same item's mutation lifecycle and persisted mirror.
async fn plan_rejections_are_atomic_and_mutations_are_owner_scoped() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let p = format!("/api/pipelines/{PAUSED}");
    let (_, body) = call(
        &app,
        "POST",
        &format!("{p}/plan"),
        "alice",
        Some(json!({"items": []})),
    )
    .await;
    assert_eq!(body, json!({"added": []}));
    assert_eq!(work_plan_revision(&pool).await, 0);
    let (st, _) = call(
        &app,
        "POST",
        &format!("{p}/plan"),
        "alice",
        Some(json!({"items": [{"title": "valid"}, {"title": 7}]})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, body) = call(&app, "GET", &format!("{p}/plan"), "alice", None).await;
    assert_eq!(
        body["plan"],
        json!([]),
        "mixed invalid batch must insert nothing"
    );
    assert_eq!(work_plan_revision(&pool).await, 0);

    let (_, body) = call(
        &app,
        "POST",
        &format!("{p}/plan"),
        "alice",
        Some(json!({"items": [{"title": "Owned"}]})),
    )
    .await;
    let id = body["added"][0]["id"].as_str().unwrap();
    let item_uri = format!("{p}/plan/{id}");
    for (method, uri, body) in [
        (
            "POST",
            format!("{p}/plan"),
            Some(json!({"items": [{"title": "intruder"}]})),
        ),
        (
            "PATCH",
            item_uri.clone(),
            Some(json!({"title": "intruder"})),
        ),
        ("DELETE", item_uri.clone(), None),
        (
            "PATCH",
            format!("{p}/settings"),
            Some(json!({"maxParallelItems": 32})),
        ),
        ("POST", format!("{p}/stop"), None),
    ] {
        let (st, body) = call(&app, method, &uri, "bob", body).await;
        assert_eq!(
            (st, body),
            (StatusCode::OK, json!({"error": "Pipeline not found"})),
            "{method} {uri}"
        );
    }
    assert_eq!(work_plan_revision(&pool).await, 1);
    let (_, body) = call(&app, "GET", &format!("{p}/plan"), "alice", None).await;
    assert_eq!(body["plan"].as_array().unwrap().len(), 1);
    assert_eq!(body["plan"][0]["title"], "Owned");
    for patch in [
        json!({"status": "done"}),
        json!({"touches": 1}),
        json!({"unexpected": true}),
    ] {
        let (st, body) = call(&app, "PATCH", &item_uri, "alice", Some(patch)).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    assert_eq!(work_plan_revision(&pool).await, 1);
    let (_, body) = call(
        &app,
        "PATCH",
        &item_uri,
        "alice",
        Some(json!({"status": "skipped"})),
    )
    .await;
    assert_eq!(body["item"]["status"], "skipped");
    let (_, body) = call(&app, "DELETE", &item_uri, "alice", None).await;
    assert_eq!(
        body,
        json!({"error": "Cannot delete a 'skipped' item — mark it skipped instead."})
    );
    assert_eq!(work_plan_revision(&pool).await, 2);
    call(
        &app,
        "PATCH",
        &item_uri,
        "alice",
        Some(json!({"status": "pending"})),
    )
    .await;
    let (_, body) = call(&app, "DELETE", &item_uri, "alice", None).await;
    assert_eq!(body, json!({"deleted": true}));
    assert_eq!(work_plan_revision(&pool).await, 4);
    let (_, body) = call(&app, "GET", &format!("{p}/plan"), "alice", None).await;
    assert_eq!(body["plan"], json!([]));
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn checkpoint_and_resume_refusals_preserve_state() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let p = format!("/api/pipelines/{PAUSED}");
    let (_, before) = call(&app, "GET", &format!("{p}/checkpoints"), "alice", None).await;
    let seq = before["checkpoints"][0]["seq"].as_i64().unwrap();
    let uri = format!("{p}/checkpoints/{seq}");
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "bob",
        Some(json!({"previousOutput": "intruder"})),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Pipeline not found"})
        )
    );
    for output in [Value::Null, json!(42), json!([])] {
        let (st, body) = call(
            &app,
            "PATCH",
            &uri,
            "alice",
            Some(json!({"previousOutput": output})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let (st, body) = call(
        &app,
        "POST",
        &format!("/api/pipelines/{RUNNING}/resume"),
        "alice",
        Some(json!({})),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::CONFLICT,
            json!({"error": "Pipeline is running"})
        )
    );
    for from in [json!(-1), json!(0.5), json!(999_999)] {
        let (st, body) = call(
            &app,
            "POST",
            &format!("{p}/resume"),
            "alice",
            Some(json!({"fromSeq": from})),
        )
        .await;
        assert_eq!(
            (st, body),
            (
                StatusCode::NOT_FOUND,
                json!({"error": "Checkpoint not found"})
            )
        );
    }
    let (_, after) = call(&app, "GET", &format!("{p}/checkpoints"), "alice", None).await;
    assert_eq!(after, before);
    assert_eq!(work_plan_revision(&pool).await, 0);
    // Empty output is valid and must preserve the checkpoint's other fields.
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(json!({"previousOutput": ""})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["checkpoint"]["state"],
        json!({"previousOutput": "", "visits": {"n1": 1}})
    );
    pool.close().await;
    drop(pg);
}

/// Known issue #83: plan item text may quote the vault placeholder syntax
/// over REST; a lane field that is handed on still may not.
#[tokio::test]
async fn plan_item_text_may_quote_vault_syntax() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let p = format!("/api/pipelines/{PAUSED}/plan");
    let quoted = "Never put `{{ secret:key }}` or `${vault.token}` in a command";
    let (st, body) = call(
        &app,
        "POST",
        &p,
        "alice",
        Some(json!({"items": [{"title": quoted, "detail": quoted, "acceptance": [quoted]}]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["added"][0]["detail"], quoted);
    assert_eq!(body["added"][0]["acceptance"], json!([quoted]));
    let item = format!("{p}/{}", body["added"][0]["id"].as_str().unwrap());
    let (st, body) = call(
        &app,
        "PATCH",
        &item,
        "alice",
        Some(json!({"detail": format!("{quoted}!"), "acceptance": [quoted]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["item"]["detail"], format!("{quoted}!"));
    let (st, _) = call(
        &app,
        "PATCH",
        &item,
        "alice",
        Some(json!({"touches": ["{{secret:k}}/**"]})),
    )
    .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    pool.close().await;
    drop(pg);
}

/// Known issue #10: a malformed id is 400, an unknown one 404, and neither
/// that nor a failing query ever puts SQL text in the body.
#[tokio::test]
async fn pipeline_lookup_rejects_malformed_ids_and_never_leaks_sql() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let no_sql = |body: &Value| {
        let text = body.to_string().to_lowercase();
        for leak in ["select", "failed query", "pipelines\"", "params:", "$1"] {
            assert!(!text.contains(leak), "SQL leaked ({leak}): {body}");
        }
    };
    for id in [
        "e975a9be",
        "not-a-uuid",
        "cccccccc-0000-4000-8000-00000000000z",
        "%20",
    ] {
        let (st, body) = call(&app, "GET", &format!("/api/pipelines/{id}"), "alice", None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{id}: {body}");
        assert_eq!(
            body,
            json!({"error": "Invalid pipeline id: expected a full UUID"})
        );
        no_sql(&body);
    }
    let unknown = "cccccccc-0000-4000-8000-0000000000ff";
    let (st, body) = call(
        &app,
        "GET",
        &format!("/api/pipelines/{unknown}"),
        "alice",
        None,
    )
    .await;
    assert_eq!(
        (st, &body),
        (
            StatusCode::NOT_FOUND,
            &json!({"error": "Pipeline not found"})
        )
    );
    // Forced database error: the table is gone, the query fails.
    sqlx::query("ALTER TABLE pipelines RENAME TO pipelines_gone")
        .execute(&pool)
        .await
        .unwrap();
    let (st, body) = call(
        &app,
        "GET",
        &format!("/api/pipelines/{PAUSED}"),
        "alice",
        None,
    )
    .await;
    assert_eq!(
        (st, &body),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"error": "Internal server error"})
        )
    );
    no_sql(&body);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn pipeline_output_pages_use_character_offsets_and_check_ownership_issue53() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    sqlx::query(
        "INSERT INTO pipeline_nodes (pipeline_id, node_key, name, role, system_prompt, ordinal, output)
         VALUES ($2::uuid, 'n1', 'Test stage', 'general', '', 0, $1)",
    )
    .bind("a😀é")
    .bind(PAUSED)
    .execute(&pool)
    .await
    .unwrap();
    let app = app(&pool);
    let read = |user, query| {
        let uri = format!("/api/pipelines/{PAUSED}?{query}");
        let app = &app;
        async move { call(app, "GET", &uri, user, None).await }
    };

    for (query, expected) in [
        (
            "text=n1&limit=2",
            json!({"text":"a😀","offset":0,"total":3,"nextOffset":2}),
        ),
        (
            "text=n1&offset=2",
            json!({"text":"é","offset":2,"total":3,"nextOffset":null}),
        ),
        (
            "text=n1&offset=4",
            json!({"text":"","offset":3,"total":3,"nextOffset":null}),
        ),
    ] {
        let (st, body) = read("alice", query).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"id":"n1","page":expected}));
    }

    let (st, body) = read("alice", "text=n1&offset=-1").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, json!({"error":"Invalid request data"}));
    let missing = read("alice", "text=missing").await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND, "{}", missing.1);
    let foreign = read("bob", "text=n1").await;
    assert_eq!(
        foreign,
        (StatusCode::NOT_FOUND, json!({"error":"Pipeline not found"}))
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn pipeline_read_benchmark_returns_complete_owner_scoped_responses() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let uri = format!("/api/pipelines/{PAUSED}");
    // Observational benchmark, no wall-clock threshold on shared CI hosts.
    let started = std::time::Instant::now();
    for _ in 0..32 {
        let (st, body) = call(&app, "GET", &uri, "alice", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["pipeline"]["id"], PAUSED);
        assert_eq!(body["pipeline"]["status"], "paused");
        assert!(body["plan"].is_array(), "{body}");
        assert!(body["budget"].is_object(), "{body}");
    }
    eprintln!("32 native pipeline GETs: {:?}", started.elapsed());
    assert_eq!(work_plan_revision(&pool).await, 0);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn recipe_import_rejects_malformed_parameters_without_insert_and_strips_unknown_keys() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let recipe = |param: Value| {
        json!({ "recipe": json!({
            "octipusRecipe": 1, "name": "Imported",
            "steps": [{ "name": "S", "topic": "general", "promptTemplate": "{{param.goal}}" }],
            "parameters": [param],
        }).to_string() })
    };
    let def = || json!({ "key": "goal", "inputType": "string", "requirement": "required" });
    for (field, bad) in [
        ("description", json!(1)),
        ("description", Value::Null),
        ("default", json!(true)),
        ("options", json!("a")),
        ("options", json!([1])),
    ] {
        let mut p = def();
        p[field] = bad.clone();
        let (st, body) = call(
            &app,
            "POST",
            "/api/pipelines/templates/import",
            "alice",
            Some(recipe(p)),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{field}={bad}: {body}");
        assert!(
            body["error"].as_str().unwrap_or_default().contains(field),
            "{body}"
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pipeline_templates")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "a refused import must not insert");

    let mut p = def();
    p["extra"] = json!("dropped");
    let (st, body) = call(
        &app,
        "POST",
        "/api/pipelines/templates/import",
        "alice",
        Some(recipe(p)),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let stored: String =
        sqlx::query_scalar("SELECT parameters::text FROM pipeline_templates WHERE id = $1::uuid")
            .bind(body["id"].as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap(),
        json!([def()])
    );
    pool.close().await;
    drop(pg);
}
