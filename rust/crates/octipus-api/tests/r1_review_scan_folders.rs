//! R1 review M2: a scan claim is pending until its document is recorded.
//! Only a completed claim lets a later sweep unlink the source; a fresh
//! pending claim (another run filing it) leaves the file alone, a stale one
//! (a run that crashed between claim and ingestion) is taken over and filed.
//! A stale claim whose run did ingest the document but crashed before
//! recording it adopts that document instead of filing the content twice.
//!
//! Deliberate deviation from Node (src/core/documents/scan-folders/sweep.ts:163),
//! where any existing content row reads as "filed before" and the source is
//! unlinked although nothing was ingested.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "0b6a52f4-6f0e-4a8e-b4f4-6f3b9c1d2e11";
const TOKEN: &str = "r1-scan-admin";

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, true)")
        .bind(ADMIN)
        .bind(TOKEN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES ($1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(ADMIN).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let session = json!({
        "userId": ADMIN, "username": TOKEN, "isAdmin": true,
        "createdAt": now.to_rfc3339(), "lastActivityAt": now.to_rfc3339(),
        "expiresAt": (now + chrono::Duration::hours(1)).to_rfc3339()
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(TOKEN))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

fn key(content: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(content.as_bytes()))
}

async fn claim(pool: &PgPool, folder: &str, content: &str, age: &str, document: Option<&str>) {
    sqlx::query(
        "INSERT INTO scan_folder_files (folder_id, key, name, document_id, filed_at)
         VALUES ($1::uuid, $2, 'x', $3::uuid, now() - $4::interval)",
    )
    .bind(folder)
    .bind(key(content))
    .bind(document)
    .bind(age)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn only_completed_claims_unlink_and_stale_pending_ones_are_taken_over() {
    let (_pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let docs = tempfile::tempdir().unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.documentsPath', $1, 'string', 'workspace')")
        .bind(docs.path().to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let folder: String = sqlx::query_scalar(
        "INSERT INTO scan_folders (user_id, path, label) VALUES ($1::uuid, $2, 'Inbox') RETURNING id::text",
    )
    .bind(ADMIN)
    .bind(dir.path().to_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    for (name, content) in [
        ("fresh.txt", "pending elsewhere"),
        ("stale.txt", "crashed before ingestion"),
        ("done.txt", "filed before"),
        ("new.txt", "never seen"),
        ("orphan.txt", "ingested, then crashed"),
    ] {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    claim(&pool, &folder, "pending elsewhere", "1 minute", None).await;
    claim(&pool, &folder, "crashed before ingestion", "1 hour", None).await;
    let earlier = "7a1f6d0e-1b2c-4d3e-8f40-5a6b7c8d9e0f";
    claim(&pool, &folder, "filed before", "1 hour", Some(earlier)).await;
    claim(&pool, &folder, "ingested, then crashed", "1 hour", None).await;
    let decoy = docs.path().join("decoy-stored.txt");
    let decoy_body = "INGESTED, THEN CRASHED";
    assert_eq!(decoy_body.len(), "ingested, then crashed".len());
    std::fs::write(&decoy, decoy_body).unwrap();
    sqlx::query(
        "INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path, status, metadata, created_at)
         VALUES ($1, 'decoy-stored.txt', 'decoy.txt', 'text/plain', $2, $3, 'queued',
                 jsonb_build_object('source', 'scan_folder', 'scanFolderId', $4::text), now() - interval '1 minute')",
    )
    .bind(ADMIN)
    .bind(i32::try_from(decoy_body.len()).unwrap())
    .bind(decoy.to_str().unwrap())
    .bind(&folder)
    .execute(&pool)
    .await
    .unwrap();
    let stored = docs.path().join("orphan-stored.txt");
    std::fs::write(&stored, "ingested, then crashed").unwrap();
    let orphan: String = sqlx::query_scalar(
        "INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path, status, metadata)
         VALUES ($1, 'orphan-stored.txt', 'orphan.txt', 'text/plain', $2, $3, 'queued',
                 jsonb_build_object('source', 'scan_folder', 'scanFolderId', $4::text, 'scanFolder', 'Inbox'))
         RETURNING id::text",
    )
    .bind(ADMIN)
    .bind(i32::try_from("ingested, then crashed".len()).unwrap())
    .bind(stored.to_str().unwrap())
    .bind(&folder)
    .fetch_one(&pool)
    .await
    .unwrap();
    // The scan only takes files untouched for 30 s.
    tokio::time::sleep(Duration::from_secs(31)).await;

    let env: Env = [("MODULES_ENABLED".to_owned(), "scan-folders".to_owned())].into();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/scan-folders/{folder}/scan"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    let reply = app.oneshot(request).await.unwrap();
    let status = reply.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(reply.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["filed"], 3, "{body}");
    assert_eq!(body["failed"], 0, "{body}");

    let left = |n: &str| dir.path().join(n).exists();
    assert!(left("fresh.txt"), "a pending claim keeps its source");
    assert!(
        !left("stale.txt"),
        "a stale pending claim is filed, then unlinked"
    );
    assert!(!left("done.txt"), "a completed claim unlinks");
    assert!(!left("new.txt"));
    assert!(
        !left("orphan.txt"),
        "an adopted document unlinks its source"
    );

    let documents: Vec<String> =
        sqlx::query_scalar("SELECT original_name FROM documents ORDER BY original_name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        documents,
        ["decoy.txt", "new.txt", "orphan.txt", "stale.txt"],
        "the orphan is adopted, not filed twice"
    );
    let adopted: Option<String> =
        sqlx::query_scalar("SELECT document_id::text FROM scan_folder_files WHERE key = $1")
            .bind(key("ingested, then crashed"))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(adopted.as_deref(), Some(orphan.as_str()));
    let pending: Option<Option<String>> =
        sqlx::query_scalar("SELECT document_id::text FROM scan_folder_files WHERE key = $1")
            .bind(key("pending elsewhere"))
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(pending, Some(None), "the fresh claim is untouched");
    let taken: Option<String> =
        sqlx::query_scalar("SELECT document_id::text FROM scan_folder_files WHERE key = $1")
            .bind(key("crashed before ingestion"))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(taken.is_some(), "the taken-over claim records its document");
    pool.close().await;
}

/// A queued orphan document in `folder`'s documents directory, stored with
/// `content`; `job` also gives it the processing job its run wrote.
async fn orphan(
    pool: &PgPool,
    docs: &std::path::Path,
    folder: &str,
    content: &str,
    job: bool,
) -> String {
    let stored = docs.join(format!("{}.txt", &key(content)[7..19]));
    std::fs::write(&stored, content).unwrap();
    let id: String = sqlx::query_scalar(
        "INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path, status, metadata)
         VALUES ($1, 'stored.txt', 'orphan.txt', 'text/plain', $2, $3, 'queued',
                 jsonb_build_object('source', 'scan_folder', 'scanFolderId', $4::text))
         RETURNING id::text",
    )
    .bind(ADMIN)
    .bind(i32::try_from(content.len()).unwrap())
    .bind(stored.to_str().unwrap())
    .bind(folder)
    .fetch_one(pool)
    .await
    .unwrap();
    if job {
        sqlx::query(
            "INSERT INTO background_jobs (kind, status, user_id, title, payload)
             VALUES ('document', 'queued', $1::uuid, 'orphan.txt', jsonb_build_object('documentId', $2::text))",
        )
        .bind(ADMIN)
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
    }
    id
}

async fn scan(pool: &PgPool, folder: &str) -> Value {
    let env: Env = [("MODULES_ENABLED".to_owned(), "scan-folders".to_owned())].into();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/scan-folders/{folder}/scan"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    let reply = app.oneshot(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(reply.into_body(), usize::MAX).await.unwrap()).unwrap()
}

/// R1 review of b02c4442: an adopted orphan gets exactly one processing job
/// (written if its run crashed before the job, never duplicated), and a
/// transient error while recovering leaves no failure key, so the unchanged
/// source is retried and adopted on the next tick.
#[tokio::test]
async fn adoption_queues_one_job_and_a_failed_recovery_is_retried() {
    let (_pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let docs = tempfile::tempdir().unwrap();
    let folder: String = sqlx::query_scalar(
        "INSERT INTO scan_folders (user_id, path, label) VALUES ($1::uuid, $2, 'Inbox') RETURNING id::text",
    )
    .bind(ADMIN)
    .bind(dir.path().to_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    let cases = [
        ("no-job.txt", "crashed before its job", false),
        ("job.txt", "crashed after its job", true),
        ("transient.txt", "recovery fails once", false),
    ];
    let mut ids = vec![];
    for (name, content, job) in cases {
        std::fs::write(dir.path().join(name), content).unwrap();
        claim(&pool, &folder, content, "1 hour", None).await;
        ids.push(orphan(&pool, docs.path(), &folder, content, job).await);
    }
    // One transient failure: the recovery's job write for the third orphan.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION r1_fail() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF NEW.payload->>'documentId' = '{}' THEN RAISE EXCEPTION 'transient'; END IF;
           RETURN NEW;
         END $$",
        ids[2]
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER r1_fail BEFORE INSERT ON background_jobs FOR EACH ROW EXECUTE FUNCTION r1_fail()")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(31)).await;

    let first = scan(&pool, &folder).await;
    assert_eq!(first["filed"], 2, "{first}");
    assert_eq!(first["failed"], 1, "{first}");
    let left = |n: &str| dir.path().join(n).exists();
    assert!(!left("no-job.txt") && !left("job.txt"));
    assert!(left("transient.txt"), "a failed recovery keeps its source");
    let failure_keys: i64 =
        sqlx::query_scalar("SELECT count(*) FROM scan_folder_files WHERE key LIKE 'failed:%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        failure_keys, 0,
        "a transient recovery error is not a failed file"
    );

    sqlx::query("DROP TRIGGER r1_fail ON background_jobs")
        .execute(&pool)
        .await
        .unwrap();
    let second = scan(&pool, &folder).await;
    assert_eq!(second["filed"], 1, "{second}");
    assert_eq!(second["failed"], 0, "{second}");
    assert!(!left("transient.txt"), "the unchanged source is retried");

    for (id, (_, content, _)) in ids.iter().zip(cases) {
        let jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM background_jobs WHERE kind = 'document' AND payload->>'documentId' = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 1, "{content}: exactly one processing job");
        let adopted: Option<String> =
            sqlx::query_scalar("SELECT document_id::text FROM scan_folder_files WHERE key = $1")
                .bind(key(content))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(adopted.as_deref(), Some(id.as_str()), "{content}: adopted");
    }
    let documents: i64 = sqlx::query_scalar("SELECT count(*) FROM documents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(documents, 3, "nothing filed twice");
    pool.close().await;
}
