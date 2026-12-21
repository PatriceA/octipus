//! Additional QA cases reuse isolated databases and the live Node oracle.
use super::*;
use octipus_artifacts::repository::{
    CREDENTIAL_REFUSAL, NewVersion, create_share_link, create_version, get_by_id, get_share_link,
};
use octipus_artifacts::version_writer::{bundle_file_path, copy_bundle};
use octipus_security::crypto::sha256_hex;

#[test]
fn revocation_retention_boundary_and_artifact_isolation() {
    let rev = ViewerRevocations::default();
    rev.revoke("first", 100_000);
    rev.revoke("second", 186_400);
    assert!(rev.is_revoked("first", 100_000.0));
    assert!(!rev.is_revoked("first", 100_000.5));
    assert!(rev.is_revoked("second", 186_400.0));
    assert!(!rev.is_revoked("unknown", 0.0));
    rev.revoke("third", 186_401);
    assert!(!rev.is_revoked("first", 0.0));
    assert!(rev.is_revoked("second", 186_400.0));
}

#[test]
fn bundle_copy_handles_absent_source_and_unwritable_layout() {
    let root = tempfile::tempdir().unwrap();
    assert!(!copy_bundle(root.path(), A1, "absent", "dest"));
    assert!(!bundle_file_path(root.path(), A1, "dest").exists());
    let source = bundle_file_path(root.path(), A1, "source");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, b"\x00\xffbundle").unwrap();
    let blocked = root.path().join(A1).join("blocked");
    std::fs::write(&blocked, "file, not directory").unwrap();
    assert!(!copy_bundle(root.path(), A1, "source", "blocked"));
    assert!(copy_bundle(root.path(), A1, "source", "copied"));
    assert_eq!(
        std::fs::read(bundle_file_path(root.path(), A1, "copied")).unwrap(),
        std::fs::read(source).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(blocked).unwrap(),
        "file, not directory"
    );
}

#[tokio::test]
async fn live_node_matches_extra_render_csp_and_slug_boundaries() {
    let data = json!({"rows": [], "nil": null, "obj": {"zero": 0}, "value": "{{data.obj.zero}}"});
    let mut ops = Vec::new();
    for template in [
        "{{#each data.rows}}no{{/each}}end",
        "{{#each data.nil}}no{{/each}}end",
        "{{#each data.obj}}no{{/each}}end",
        "{{data.obj.zero}}|{{data.absent}}|{{data.nil}}",
        "<a href={{data.value}}>x</a>",
        "{{#each data.rows}}<script>x()</script>{{/each}}",
    ] {
        ops.push(json!({"fn": "render", "template": template, "data": data}));
    }
    for html in [
        "<script>",
        "<ScRiPt type='module'>x()</sCrIpT><p>safe</p>",
        "<script type='application/json'>{\"x\":1}</script>",
        "<button/onCLICK='return false'>Go</button>",
        "<script src='https://invalid.test/x'></script>",
        "<ſcript>x</ſcript><p on\u{212a}eydown='x()'>safe</p>",
    ] {
        ops.push(json!({"fn": "sanitize", "html": html}));
        ops.push(json!({"fn": "extract", "html": html}));
    }
    for value in [
        json!([]),
        json!([null, [], [null, true]]),
        json!("\u{2029}\u{3000}\u{0085}"),
        json!(-0.0),
        json!(1e-7),
    ] {
        ops.push(json!({"fn": "escape", "value": value}));
    }
    for value in [
        "https://a:0",
        "https://a:99999",
        "https://a:100000",
        "https://a\r\nX: y",
        "https://a/path",
        "https://user@a",
        "https://a?x",
        "https://a#x",
        "https://a_",
        "https://*.example.test",
    ] {
        ops.push(json!({"fn": "origin", "value": value}));
    }
    for hash in [
        "0".repeat(64),
        "F".repeat(64),
        "0".repeat(63),
        "0".repeat(65),
        "é".repeat(32),
    ] {
        ops.push(json!({"fn": "csp", "input": {"scriptSha256s": [hash], "network": "none"}}));
    }
    for slug in [
        "a".repeat(62),
        "a".repeat(63),
        "a".repeat(64),
        "report-99".into(),
        "report-0002".into(),
    ] {
        ops.push(json!({"fn": "suggest", "ws": W1, "slug": slug, "public": false}));
    }
    let from_node = {
        let (pg, _db, bundles) = seeded().await;
        normalise(&node(&pg, bundles.path(), &ops))
    };
    assert_same(&rust_answer(&ops).await, &from_node, "live Node edge cases");
}

#[tokio::test]
async fn slug_suffix_exhaustion_stops_at_99_and_reuses_first_gap() {
    let (_pg, db, _bundles) = seeded().await;
    sqlx::query(
        "INSERT INTO artifacts (slug, workspace_id, created_by_user_id, title, type, visibility) \
         SELECT 'full-' || n, $1::uuid, $2::uuid, 'Full', 'html', 'private' FROM generate_series(2, 99) n",
    )
    .bind(W1).bind(U1).execute(&db).await.unwrap();
    assert_eq!(
        suggest_free_slug(&db, W1, "full", false).await.unwrap(),
        None
    );
    sqlx::query("UPDATE artifacts SET deleted_at = now() WHERE workspace_id = $1::uuid AND slug = 'full-57'")
        .bind(W1).execute(&db).await.unwrap();
    assert_eq!(
        suggest_free_slug(&db, W1, "full-99", false)
            .await
            .unwrap()
            .as_deref(),
        Some("full-57")
    );
    assert_eq!(
        suggest_free_slug(&db, W2, "full", false)
            .await
            .unwrap()
            .as_deref(),
        Some("full-2")
    );
}

#[tokio::test]
async fn credential_rejections_leave_versions_links_and_current_pointer_unchanged() {
    let (_pg, db, _bundles) = seeded().await;
    let before = state(&db).await;
    let forbidden = ["{{", " SeCrEt :qa}}"].concat();
    for field in 0..7 {
        let mut v = NewVersion {
            artifact_id: A1,
            html_template: "<p>safe</p>",
            css: "",
            change_summary: "edit",
            created_by_user_id: Some(U1),
            ..NewVersion::default()
        };
        match field {
            0 => v.artifact_id = &forbidden,
            1 => v.html_template = &forbidden,
            2 => v.css = &forbidden,
            3 => v.change_summary = &forbidden,
            4 => v.js_bundle_sha256 = Some(&forbidden),
            5 => v.schema_json = Some(&forbidden),
            _ => v.created_by_user_id = Some(&forbidden),
        }
        assert_eq!(
            create_version(&db, &v).await.unwrap_err().to_string(),
            CREDENTIAL_REFUSAL
        );
    }
    for scope in [
        json!({"rows": [null, {"deep": forbidden}]}),
        json!({forbidden: false}),
    ] {
        assert_eq!(
            create_share_link(&db, A1, "hash", FAR * 1000, U1, &scope)
                .await
                .unwrap_err()
                .to_string(),
            CREDENTIAL_REFUSAL
        );
    }
    assert_eq!(state(&db).await, before);
}

fn clock_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[tokio::test]
async fn documented_prototype_lookup_deviation_is_explicit() {
    let template = "{{data.x.constructor}}|{{data.__proto__}}";
    let data = json!({"x": {}});
    let ops = [json!({"fn": "render", "template": template, "data": data})];
    let from_node = {
        let (pg, _db, bundles) = seeded().await;
        node(&pg, bundles.path(), &ops)
    };
    let expected_node = format!(
        "{}|{}",
        escape_template_value(Some(&json!("function Object() { [native code] }"))).unwrap(),
        escape_template_value(Some(&json!("[object Object]"))).unwrap()
    );
    assert_eq!(from_node["out"][0], expected_node);
    // Recorded deviation: Rust resolves JSON own properties only. This test
    // documents the difference; it does not count it as parity.
    assert_eq!(render_template(template, &data, None).unwrap(), "|");
    assert_eq!(
        render_template(
            "{{data.x.constructor}}",
            &json!({"x": {"constructor": "own"}}),
            None
        )
        .unwrap(),
        "own"
    );
}

#[tokio::test]
async fn viewer_token_expiry_boundary_and_invalid_link_ids() {
    let (_pg, db, _bundles) = seeded().await;
    let now = 1_800_000_000_000_i64;
    let key = ArtifactTokenKey::resolve(None, Some(JWT_SECRET)).unwrap();
    let rev = ViewerRevocations::default();
    let signed = token(A1, W1, now / 1000 - 1, now / 1000, None);
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &signed, A1, now + 999)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &signed, A1, now + 1000)
            .await
            .unwrap()
            .is_none()
    );
    let missing = token(A1, W1, now / 1000 - 1, FAR, Some(A6));
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &missing, A1, now)
            .await
            .unwrap()
            .is_none()
    );
    let malformed = token(A1, W1, now / 1000 - 1, FAR, Some("not-a-uuid"));
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &malformed, A1, now)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn minted_tokens_store_only_hash_and_clamp_extreme_ttls() {
    let (_pg, db, _bundles) = seeded().await;
    for (ttl, expected_seconds) in [
        (f64::MIN, 60),
        (60.0, 60),
        (2_592_000.0, 2_592_000),
        (f64::MAX, 2_592_000),
    ] {
        let before = clock_ms();
        let minted = mint_share_link(&db, A1, U1, ttl, Some(&Value::Null))
            .await
            .unwrap();
        let after = clock_ms();
        let stored = get_share_link(&db, &minted.id).await.unwrap().unwrap();
        assert!(
            (before + expected_seconds * 1000..=after + expected_seconds * 1000)
                .contains(&stored.expires_ms)
        );
        assert_eq!(minted.token.len(), 64);
        assert!(
            minted
                .token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_eq!(stored.token_hash, sha256_hex(minted.token.as_bytes()));
        assert_ne!(stored.token_hash, minted.token);
        let verified = verify_share_link_token(&db, &minted.token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified.scope, json!({}));
        sqlx::query("UPDATE artifact_share_links SET revoked_at = now() WHERE id = $1::uuid")
            .bind(&minted.id)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            verify_share_link_token(&db, &minted.token)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn viewer_link_expiry_uses_milliseconds_and_checks_live_state() {
    let (_pg, db, _bundles) = seeded().await;
    let now = 1_800_000_000_000_i64;
    let key = ArtifactTokenKey::resolve(None, Some(JWT_SECRET)).unwrap();
    let rev = ViewerRevocations::default();
    let signed = token(A1, W1, now / 1000 - 1, now / 1000 + 60, Some(L1));
    sqlx::query("UPDATE artifact_share_links SET expires_at = to_timestamp($1::double precision / 1000) WHERE id = $2::uuid")
        .bind(now).bind(L1).execute(&db).await.unwrap();
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &signed, A1, now)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &signed, A1, now + 1)
            .await
            .unwrap()
            .is_none()
    );
    let no_link = token(A1, W1, now / 1000 - 1, now / 1000 + 60, None);
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &no_link, A1, now)
            .await
            .unwrap()
            .is_some()
    );
    sqlx::query("UPDATE artifacts SET workspace_id = $1::uuid WHERE id = $2::uuid")
        .bind(W2)
        .bind(A1)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &no_link, A1, now)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query(
        "UPDATE artifacts SET workspace_id = $1::uuid, deleted_at = now() WHERE id = $2::uuid",
    )
    .bind(W1)
    .bind(A1)
    .execute(&db)
    .await
    .unwrap();
    assert!(get_by_id(&db, A1).await.unwrap().is_none());
    assert!(
        authorize_artifact_viewer_token(&db, &rev, &key, &no_link, A1, now)
            .await
            .unwrap()
            .is_none()
    );
}

/// Informational benchmark: no machine-speed assertion that can become flaky.
#[test]
#[ignore = "run explicitly to measure the critical render path"]
fn render_throughput_benchmark() {
    let rows = (0..100)
        .map(|i| json!({"text": format!("row {i} <&>")}))
        .collect::<Vec<_>>();
    let data = json!({"rows": rows});
    let template = "{{#each data.rows}}<p>{{this.text}}</p>{{/each}}";
    let expected = render_template(template, &data, None).unwrap();
    let start = std::time::Instant::now();
    for _ in 0..1000 {
        assert_eq!(
            std::hint::black_box(
                render_template(template, std::hint::black_box(&data), None).unwrap()
            ),
            expected
        );
    }
    eprintln!(
        "render benchmark: 1000 renders x 100 rows in {:?}",
        start.elapsed()
    );
}
