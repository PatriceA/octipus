use super::*;

// Abort on panic too; this test never leaves its listener running.
struct Stop(tokio::task::AbortHandle);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Isolated lifecycle, conflict and socket delivery checks.
async fn native_leases_conflict_renew_expire_and_publish_to_subscribers() {
    let files = tempfile::tempdir().unwrap();
    let (_pg, pool) = start().await;
    let (w, state) = dark_world(pool.clone(), &["spaces", "gateway"]);
    seed(&w).await;
    w.exec(&format!(
        "INSERT INTO settings (key, value, category) VALUES ('workspace.rootPath', '{}', 'workspace');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{BOB}', 'editor')",
        files.path().display()
    ))
    .await;
    w.session("lease-alice", ALICE, 3_600_000, 0).await;
    w.session("lease-bob", BOB, 3_600_000, 0).await;
    let alice = [("authorization", "Bearer lease-alice")];
    let bob = [("authorization", "Bearer lease-bob")];
    let uri = format!("/api/spaces/{SPACE}/file-leases");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let server_guard = server.abort_handle();
    let _stop = Stop(server_guard);
    let (mut socket, connection) = gateway_login(addr, "lease-bob").await;
    state.gateway().unwrap().with_context(&connection, |ctx| {
        ctx.resources.insert(format!("space:{SPACE}"));
    });
    let started = Instant::now();
    let acquired = w
        .call_json("POST", &uri, &alice, &json!({"path": "./docs//plan.md"}))
        .await;
    assert_eq!(
        (acquired.0, acquired.2),
        (StatusCode::OK, None),
        "{}",
        acquired.1
    );
    assert_eq!(acquired.1["lease"]["path"], "docs/plan.md");
    let published = next_frame(&mut socket, |f| f["type"] == "file.leases").await;
    assert_eq!(published["spaceId"], SPACE);
    assert_eq!(published["leases"].as_array().unwrap().len(), 1);
    assert_eq!(published["leases"][0]["path"], "docs/plan.md");
    eprintln!(
        "native lease acquire and socket delivery: {:?}",
        started.elapsed()
    );

    for path in ["docs", "docs/plan.md", "docs/plan.md/child"] {
        let conflict = w
            .call_json("POST", &uri, &bob, &json!({"path": path}))
            .await;
        assert_eq!(conflict.0, StatusCode::CONFLICT, "{}", conflict.1);
        assert_eq!(conflict.1["code"], "lease_held");
    }
    let lost = w
        .call_json(
            "POST",
            &uri,
            &bob,
            &json!({"path": "docs/plan.md", "renew": true}),
        )
        .await;
    assert_eq!(lost.0, StatusCode::CONFLICT);
    assert_eq!(lost.1["code"], "lease_lost");
    let renewed = w
        .call_json(
            "POST",
            &uri,
            &alice,
            &json!({"path": "docs/plan.md", "renew": true}),
        )
        .await;
    assert_eq!(renewed.0, StatusCode::OK, "{}", renewed.1);
    assert_eq!(
        w.call("DELETE", &format!("{uri}?path=docs/plan.md"), &bob)
            .await
            .1,
        json!({"released": false})
    );

    for invalid in [json!({"path": "../outside"}), json!({"path": "."})] {
        let response = w.call_json("POST", &uri, &alice, &invalid).await;
        assert!(response.0.is_client_error(), "{invalid}: {}", response.1);
    }
    // The global has_nul hand-over precedes every native handler. With no
    // Node listening, its observable result is the proxy's 502 response.
    let nul = w
        .call_json("POST", &uri, &alice, &json!({"path": "bad\u{0000}path"}))
        .await;
    assert_eq!(nul.0, StatusCode::BAD_GATEWAY);
    assert_eq!(nul.1, json!({"error": "upstream unavailable"}));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM file_leases")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "refused requests must not add rows");
    // Force expiry in the fixture, avoiding clock sleeps and sweeper timing.
    w.exec("UPDATE file_leases SET expires_at = now() - interval '1 minute'")
        .await;
    let lost = w
        .call_json(
            "POST",
            &uri,
            &alice,
            &json!({"path": "docs/plan.md", "renew": true}),
        )
        .await;
    assert_eq!(lost.0, StatusCode::CONFLICT);
    assert_eq!(lost.1["code"], "lease_lost");
    let takeover = w
        .call_json("POST", &uri, &bob, &json!({"path": "docs/plan.md"}))
        .await;
    assert_eq!(takeover.0, StatusCode::OK, "{}", takeover.1);
    assert_eq!(
        w.call("DELETE", &format!("{uri}?path=docs/plan.md"), &alice)
            .await
            .1,
        json!({"released": false})
    );
    assert_eq!(
        w.call("DELETE", &format!("{uri}?path=docs/plan.md"), &bob)
            .await
            .1,
        json!({"released": true})
    );
    let empty = next_frame(&mut socket, |f| {
        f["type"] == "file.leases" && f["leases"] == json!([])
    })
    .await;
    assert_eq!(empty["spaceId"], SPACE);
    assert_eq!(
        w.call("DELETE", &format!("{uri}?path=docs/plan.md"), &bob)
            .await
            .1,
        json!({"released": false})
    );
    let a_body = json!({"path": "race.md"});
    let b_body = json!({"path": "./race.md"});
    let (a, b) = tokio::join!(
        w.call_json("POST", &uri, &alice, &a_body),
        w.call_json("POST", &uri, &bob, &b_body),
    );
    let mut statuses = [a.0.as_u16(), b.0.as_u16()];
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [200, 409],
        "exactly one concurrent holder: {a:?}, {b:?}"
    );
    let winner = if a.0 == StatusCode::OK { &alice } else { &bob };
    assert_eq!(
        w.call("DELETE", &format!("{uri}?path=race.md"), winner)
            .await
            .1,
        json!({"released": true})
    );
    socket.close(None).await.unwrap();
    server.abort();
    let _ = server.await;
    pool.close().await;
}
