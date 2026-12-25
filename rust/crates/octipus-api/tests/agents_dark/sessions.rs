//! Sessions edge cases use a fresh database per test, never a shared fixture.
use super::*;

const M1: &str = "dddddddd-0000-4000-8000-000000000001";
const M2: &str = "dddddddd-0000-4000-8000-000000000002";
const M3: &str = "dddddddd-0000-4000-8000-000000000003";
const FOREIGN: &str = "dddddddd-0000-4000-8000-000000000004";

async fn messages(pool: &PgPool) {
    exec(
        pool,
        &format!(
            r#"INSERT INTO messages (id, session_id, role, content, metadata, created_at) VALUES
        ('{M1}', '{CHAT}', 'user', 'first', '{{}}', '2026-01-01T00:00:00Z'),
        ('{M2}', '{CHAT}', 'assistant', 'second', '{{}}', '2026-01-01T00:00:00Z'),
        ('{M3}', '{CHAT}', 'assistant', 'third', '{{}}', '2026-01-01T00:00:00Z'),
        ('{FOREIGN}', '{SPACE_CHAT}', 'assistant', 'private', '{{}}', '2026-01-01T00:00:00Z'),
        ('dddddddd-0000-4000-8000-000000000005', '{CHAT}', 'assistant', 'internal',
         '{{"visibility":"internal"}}', '2026-01-02T00:00:00Z');"#
        ),
    )
    .await;
}

#[tokio::test]
async fn cursor_pages_preserve_ties_visibility_and_session_boundaries() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    messages(&pool).await;
    let app = app(&pool, &["sessions"]);
    let path = format!("/api/sessions/{CHAT}/messages?page=true&limit=2");
    let (status, page) = call(&app, "GET", &path, Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["messages"].as_array().unwrap().len(), 2);
    assert_eq!(page["messages"][0]["id"], M2);
    assert_eq!(page["messages"][1]["id"], M3);
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["nextCursor"], M2);
    let (_, last) = call(&app, "GET", &format!("{path}&before={M2}"), Some("alice")).await;
    assert_eq!(last["messages"].as_array().unwrap().len(), 1);
    assert_eq!(last["messages"][0]["id"], M1);
    assert_eq!(last["hasMore"], false);
    assert_eq!(last["nextCursor"], Value::Null);
    for cursor in [M1, FOREIGN, "dddddddd-0000-4000-8000-000000000099"] {
        let (s, body) = call(
            &app,
            "GET",
            &format!("{path}&before={cursor}"),
            Some("alice"),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(body["messages"], json!([]));
    }
    for limit in [0, 101] {
        let (s, body) = call(
            &app,
            "GET",
            &format!("/api/sessions/{CHAT}/messages?page=true&limit={limit}"),
            Some("alice"),
        )
        .await;
        assert_eq!(
            (s, body),
            (
                StatusCode::BAD_REQUEST,
                json!({"error":"Page limit must be between 1 and 100"})
            )
        );
    }
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("{path}&before=invalid"),
            Some("alice")
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, filtered) = call(&app, "GET", &format!("{path}&roles=user"), Some("alice")).await;
    assert_eq!(filtered["messages"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["messages"][0]["id"], M1);
    assert_eq!(
        call(&app, "GET", &path, Some("bob")).await.0,
        StatusCode::NOT_FOUND
    );
    pool.close().await;
}

#[tokio::test]
async fn channel_history_counts_siblings_and_accepts_a_sibling_cursor() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let sibling = "cccccccc-0000-4000-8000-000000000003";
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET channel_type = 'telegram' WHERE id = '{CHAT}';
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, status)
             VALUES ('{sibling}', '{ALICE}', '{WS_A}', 'telegram', 'c1', 'chat', 'completed');
             INSERT INTO messages (id, session_id, role, content, created_at) VALUES
               ('{M1}', '{CHAT}', 'user', 'first', '2026-01-01T00:00:00Z'),
               ('{M2}', '{sibling}', 'assistant', 'second', '2026-01-02T00:00:00Z');"
        ),
    )
    .await;
    let app = app(&pool, &["sessions"]);
    let path = format!("/api/sessions/{CHAT}/messages");
    let (status, body) = call(
        &app,
        "GET",
        &format!("{path}?limit=1&offset=1"),
        Some("alice"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(body["aggregated"], true);
    assert_eq!(body["messages"][0]["id"], M2);

    let (status, body) = call(
        &app,
        "GET",
        &format!("{path}?page=true&before={M2}"),
        Some("alice"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(body["messages"][0]["id"], M1);
    pool.close().await;
}

#[tokio::test]
async fn concurrent_model_controls_allow_one_revision_and_preserve_context() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(r#"UPDATE sessions SET context = '{{"keep":"unchanged"}}' WHERE id = '{CHAT}'"#),
    )
    .await;
    let app = app(&pool, &["sessions"]);
    let path = format!("/api/sessions/{CHAT}/model-controls");
    let update = json!({"revision": 0, "overrides": []});
    let (a, b) = tokio::join!(
        send(&app, "PUT", &path, "alice", update.clone()),
        send(&app, "PUT", &path, "alice", update)
    );
    let mut statuses = [a.0.as_u16(), b.0.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "{a:?} {b:?}");
    let (_, controls) = call(&app, "GET", &path, Some("alice")).await;
    assert_eq!(controls["revision"], 1, "{controls}");
    let (_, chat) = call(&app, "GET", &format!("/api/sessions/{CHAT}"), Some("alice")).await;
    assert_eq!(chat["context"]["keep"], "unchanged");
    for revision in [json!(-1), json!(0.5), json!("1")] {
        assert_eq!(
            send(
                &app,
                "PUT",
                &path,
                "alice",
                json!({"revision":revision,"overrides":[]})
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            "alice",
            json!({"revision":1,"overrides":vec![json!({"modelName":"m","topic":"t"});101]})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            "bob",
            json!({"revision":1,"overrides":[]})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    pool.close().await;
}

#[tokio::test]
async fn distill_offer_rejects_stale_answers_and_records_never_once() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    messages(&pool).await;
    exec(&pool, &format!(
        r#"UPDATE messages SET metadata = '{{"skillNudge":{{"state":"offered","userId":"{ALICE}","offeredAt":"2026-01-01T00:00:00Z"}}}}' WHERE id IN ('{M2}', '{M3}')"#
    )).await;
    let app = app(&pool, &["sessions"]);
    let path = format!("/api/sessions/{CHAT}/distill-nudge");
    let (s, nudge) = call(&app, "GET", &path, Some("alice")).await;
    assert_eq!(s, StatusCode::OK, "{nudge}");
    assert_eq!(nudge["nudge"]["messageId"], M3);
    let (s, body) = send(
        &app,
        "POST",
        &format!("{path}/{M2}"),
        "alice",
        json!({"decision":"dismiss"}),
    )
    .await;
    assert_eq!(
        (s, body["code"].clone()),
        (StatusCode::CONFLICT, json!("lapsed"))
    );
    assert_eq!(
        send(
            &app,
            "POST",
            &format!("{path}/{M3}"),
            "bob",
            json!({"decision":"never"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "POST",
            &format!("{path}/{M3}"),
            "alice",
            json!({"decision":"invalid"})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (s, body) = send(
        &app,
        "POST",
        &format!("{path}/{M3}"),
        "alice",
        json!({"decision":"never"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["optedOut"], true);
    assert_eq!(
        call(&app, "GET", &path, Some("alice")).await.1,
        json!({"nudge":null})
    );
    let (s, body) = send(
        &app,
        "POST",
        &format!("{path}/{M3}"),
        "alice",
        json!({"decision":"never"}),
    )
    .await;
    assert_eq!(
        (s, body["code"].clone()),
        (StatusCode::CONFLICT, json!("decided"))
    );
    let pref: Option<bool> = sqlx::query_scalar(
        "SELECT (preferences->>'distillNudge')::boolean FROM users WHERE id = $1::uuid",
    )
    .bind(ALICE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pref, Some(false));
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE user_id = $1 AND details->>'via' = 'distill-nudge'",
    )
    .bind(ALICE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    pool.close().await;
}

/// A project folder must be inside the workspace files or an additional path.
async fn allow_project(pool: &PgPool, dir: &std::path::Path) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.additionalPaths', $1, 'json', 'test')",
    )
    .bind(json!([std::fs::canonicalize(dir).unwrap()]).to_string())
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn session_file_links_only_offer_readable_reports() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let project = tempfile::tempdir().unwrap();
    let pilot = tempfile::tempdir().unwrap();
    let share = project.path().join("eval.json");
    let source = pilot.path().join("eval.json");
    let neighbor = pilot.path().join("other.json");
    let report = r#"{"suite":"qwen4-baseline","passed":12}"#;
    std::fs::write(&source, report).unwrap();
    std::fs::write(&neighbor, "private pilot result").unwrap();
    std::fs::copy(&source, &share).unwrap();
    sqlx::query("UPDATE sessions SET context = $1::jsonb WHERE id = $2::uuid")
        .bind(json!({"devMode":true,"projectPath":project.path()}).to_string())
        .bind(CHAT)
        .execute(&pool)
        .await
        .unwrap();
    allow_project(&pool, project.path()).await;

    let app = app(&pool, &["sessions"]);
    let uri = |path: &std::path::Path, suffix: &str| {
        let q = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("path", path.to_str().unwrap())
            .finish();
        format!("/api/sessions/{CHAT}/files{suffix}?{q}")
    };
    for (path, readable) in [(&share, true), (&source, false), (&neighbor, false)] {
        let (status, body) = call(&app, "GET", &uri(path, "/access"), Some("alice")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"readable":readable}));
    }
    let (status, body) = call(&app, "GET", &uri(&share, ""), Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], report);
    #[cfg(unix)]
    if !rustix::process::geteuid().is_root() {
        use std::os::unix::fs::PermissionsExt as _;
        // A file can be world-readable while an ancestor denies traversal.
        let private = project.path().join("private-pilot");
        std::fs::create_dir(&private).unwrap();
        let hidden = private.join("eval.json");
        std::fs::write(&hidden, report).unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (status, body) = call(&app, "GET", &uri(&hidden, "/access"), Some("alice")).await;
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"readable":false}));
    }
    let (status, _) = call(&app, "GET", &uri(&share, "/access"), Some("bob")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One private directory: write, conflict, limits, then deletion.
async fn file_writes_enforce_versions_scope_and_byte_boundaries() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = json!({"devMode":true,"projectPath":dir.path().to_str().unwrap()});
    sqlx::query("UPDATE sessions SET context = $1::jsonb WHERE id = $2::uuid")
        .bind(ctx.to_string())
        .bind(CHAT)
        .execute(&pool)
        .await
        .unwrap();
    allow_project(&pool, dir.path()).await;
    let app = app(&pool, &["sessions"]);
    let path = format!("/api/sessions/{CHAT}/files");
    let (s, first) = send(
        &app,
        "PUT",
        &path,
        "alice",
        json!({"path":"nested/file.txt","content":"first"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{first}");
    let version = first["version"].as_str().unwrap();
    let read_path = format!("{path}?path=nested/file.txt");
    let (s, loaded) = call(&app, "GET", &read_path, Some("alice")).await;
    assert_eq!(s, StatusCode::OK, "{loaded}");
    assert_eq!(loaded["content"], "first");
    assert_eq!(loaded["version"], version);
    let (s, second) = send(
        &app,
        "PUT",
        &path,
        "alice",
        json!({"path":"nested/file.txt","content":"second","baseVersion":version}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{second}");
    assert_ne!(second["version"], version);
    let (s, stale) = send(
        &app,
        "PUT",
        &path,
        "alice",
        json!({"path":"nested/file.txt","content":"lost update","baseVersion":version}),
    )
    .await;
    assert_eq!(
        (s, stale["code"].clone()),
        (StatusCode::CONFLICT, json!("stale_version"))
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("nested/file.txt")).unwrap(),
        "second"
    );
    for (name, content, status) in [
        ("empty.txt", String::new(), StatusCode::OK),
        ("exact.txt", "é".repeat(512 * 1024), StatusCode::OK),
        (
            "large.txt",
            format!("{}x", "é".repeat(512 * 1024)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let (s, body) = send(
            &app,
            "PUT",
            &path,
            "alice",
            json!({"path":name,"content":content}),
        )
        .await;
        assert_eq!(s, status, "{body}");
    }
    assert!(!dir.path().join("large.txt").exists());
    for invalid in ["../escape.txt", "bad\0name"] {
        let (s, body) = send(
            &app,
            "PUT",
            &path,
            "alice",
            json!({"path":invalid,"content":"blocked"}),
        )
        .await;
        assert_eq!(
            (s, body["code"].clone()),
            (StatusCode::BAD_REQUEST, json!("invalid_path"))
        );
    }
    assert_eq!(
        call(&app, "GET", &read_path, Some("bob")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "PUT",
            &path,
            "bob",
            json!({"path":"nested/file.txt","content":"stolen"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    std::fs::remove_file(dir.path().join("nested/file.txt")).unwrap();
    let (s, gone) = send(
        &app,
        "PUT",
        &path,
        "alice",
        json!({"path":"nested/file.txt","content":"resurrect","baseVersion":second["version"]}),
    )
    .await;
    assert_eq!(
        (s, gone["code"].clone()),
        (StatusCode::CONFLICT, json!("stale_version"))
    );
    assert!(!dir.path().join("nested/file.txt").exists());
    pool.close().await;
}

#[tokio::test]
async fn session_read_benchmark_checks_responses_without_timing_threshold() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["sessions"]);
    let path = format!("/api/sessions/{CHAT}");
    let start = std::time::Instant::now();
    for _ in 0..100 {
        let (s, body) = call(&app, "GET", &path, Some("alice")).await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(body["id"], CHAT);
        assert_eq!(body["userId"], ALICE);
    }
    eprintln!(
        "100 authenticated session reads: {:?} (observational)",
        start.elapsed()
    );
    pool.close().await;
}

#[tokio::test]
async fn context_replacement_keeps_remote_room_like_a_js_spread() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let room = json!({"remoteSpaceId": SPACE, "roomId": SPACE_CHAT, "roomTitle": "General"});
    sqlx::query("UPDATE sessions SET context=$1::jsonb WHERE id=$2::uuid")
        .bind(json!({ "remoteRoom": room }).to_string())
        .bind(CHAT)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool, &["sessions"]);
    // Node writes `{ ...context, remoteRoom: kept }` for any non-null context.
    for (given, want) in [
        (json!([]), json!({ "remoteRoom": room })),
        (json!(["a"]), json!({ "0": "a", "remoteRoom": room })),
        (
            json!("xy"),
            json!({ "0": "x", "1": "y", "remoteRoom": room }),
        ),
        (json!(5), json!({ "remoteRoom": room })),
        (json!({ "k": 1 }), json!({ "k": 1, "remoteRoom": room })),
    ] {
        let path = format!("/api/sessions/{CHAT}");
        let (s, b) = send(&app, "PATCH", &path, "alice", json!({ "context": given })).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert_eq!(b["context"], want, "context {given}");
    }
    pool.close().await;
}

async fn upload(app: &Router, size: usize) -> (StatusCode, Value) {
    let mut data = b"--qa\r\nContent-Disposition: form-data; name=\"files\"; filename=\"big.txt\"\r\nContent-Type: text/plain\r\n\r\n".to_vec();
    data.extend(vec![b'x'; size]);
    data.extend(b"\r\n--qa--\r\n");
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{CHAT}/attachments"))
        .header("authorization", "Bearer alice")
        .header("content-type", "multipart/form-data; boundary=qa")
        .body(Body::from(data))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn attachments_take_bodies_past_axum_default_up_to_the_node_file_cap() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    sqlx::query("UPDATE sessions SET context=$1::jsonb WHERE id=$2::uuid")
        .bind(json!({"devMode": true, "projectPath": dir.path().to_str().unwrap()}).to_string())
        .bind(CHAT)
        .execute(&pool)
        .await
        .unwrap();
    allow_project(&pool, dir.path()).await;
    let app = app(&pool, &["sessions"]);
    let (s, b) = upload(&app, 3 * 1024 * 1024).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["uploaded"][0]["size"], 3 * 1024 * 1024);
    let (s, b) = upload(&app, 10 * 1024 * 1024 + 1).await;
    assert_eq!(
        (s, b),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Each attachment must contain data and be no larger than 10 MiB."})
        )
    );
    pool.close().await;
}

#[tokio::test]
async fn create_replays_a_key_node_stored() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let sha = |s: &str| octipus_security::crypto::sha256_hex(s.as_bytes());
    let key = "node-retry";
    // Node: sha256(canonical({ ...body, channelId: undefined })).
    let stored = json!({"s": "d", "f": sha(r#"{"title":"Retry"}"#),
        "v": {"status": 200, "body": {"id": CHAT, "title": "Retry"}}});
    octipus_db::kv::set(
        &pool,
        &format!("idempotency:sessions.create:{ALICE}:{}", sha(key)),
        &stored.to_string(),
        86400,
    )
    .await
    .unwrap();
    let app = app(&pool, &["sessions"]);
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/sessions")
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .header("Idempotency-Key", key)
        .body(Body::from(r#"{"title":"Retry","channelId":"fresh"}"#))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["idempotent-replayed"], "true");
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"id": CHAT, "title": "Retry"})
    );
    pool.close().await;
}
