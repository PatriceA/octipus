//! The document worker on a real Postgres (Docker, label
//! `octipus-rust-test=1`, removed on drop): no models configured, so the
//! document lands in `other`, unsummarised, recorded for index catch-up.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use octipus_core::config::Env;
use octipus_models::content::Content;
use sqlx::PgPool;

use super::drain;
use crate::AppState;
use crate::pipeline::Native;

const USER: &str = "33333333-3333-4333-8333-333333333333";

async fn doc(db: &PgPool, path: &str, mime: &str, name: &str) -> (String, String) {
    let id: String = sqlx::query_scalar(
        "INSERT INTO documents (user_id, filename, original_name, mime_type, size, storage_path)
         VALUES ($1, $2, $2, $3, 1, $4) RETURNING id::text",
    )
    .bind(USER)
    .bind(name)
    .bind(mime)
    .bind(path)
    .fetch_one(db)
    .await
    .unwrap();
    let job: String = sqlx::query_scalar(
        "INSERT INTO background_jobs (kind, user_id, title, payload)
         VALUES ('document', $1::uuid, $2, jsonb_build_object('documentId', $3::text)) RETURNING id::text",
    )
    .bind(USER)
    .bind(name)
    .bind(&id)
    .fetch_one(db)
    .await
    .unwrap();
    (id, job)
}

#[tokio::test]
async fn jobs_finish_and_documents_are_filed_or_failed() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1::uuid, 'd', 'd@example.test')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let dir = tempfile::tempdir().unwrap();
    let inbox = dir.path().join("uncategorized");
    std::fs::create_dir_all(&inbox).unwrap();
    let file = inbox.join("note.txt");
    std::fs::write(&file, "Quarterly figures and a few notes about the budget.").unwrap();
    let (good, good_job) = doc(&db, file.to_str().unwrap(), "text/plain", "note.txt").await;
    let missing = inbox.join("gone.txt");
    let (bad, bad_job) = doc(&db, missing.to_str().unwrap(), "text/plain", "gone.txt").await;

    drain(&state, &db).await.unwrap();

    let (status, category, text, path): (String, Option<String>, Option<String>, String) = sqlx::query_as(
        "SELECT status::text, category, ocr_text, storage_path FROM documents WHERE id = $1::uuid",
    )
    .bind(&good)
    .fetch_one(&db)
    .await
    .unwrap();
    let filed = dir.path().join("other").join("note.txt");
    assert_eq!(status, "completed");
    assert_eq!(category.as_deref(), Some("other"));
    assert!(text.unwrap().starts_with("Quarterly figures"));
    assert_eq!(path, filed.to_str().unwrap());
    assert!(filed.exists() && !file.exists());
    let backlog: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM index_backlog WHERE kind = 'document' AND source_id = $1 AND purpose = 'document'",
    )
    .bind(&good)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(backlog, 1);

    let job = |id: String| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                "SELECT status, result_ref, error FROM background_jobs WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        job(good_job).await,
        ("done".into(), Some(good.clone()), None)
    );
    let (status, _, error) = job(bad_job).await;
    assert_eq!(status, "error");
    assert!(
        error.as_deref().unwrap_or_default().starts_with("Error: "),
        "{error:?}"
    );
    let doc_status: String =
        sqlx::query_scalar("SELECT status::text FROM documents WHERE id = $1::uuid")
            .bind(&bad)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(doc_status, "failed");
    drop(pg);
}

#[tokio::test]
async fn an_unreadable_sheet_fails_the_document_and_its_job_without_indexing() {
    let (pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, 'd')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("finance.xlsx");
    std::fs::write(&file, super::tests::finance_workbook(false)).unwrap();
    let (id, job_id) = doc(
        &db,
        file.to_str().unwrap(),
        "application/octet-stream",
        "finance.xlsx",
    )
    .await;

    drain(&state, &db).await.unwrap();

    let (status, error, text, summary): (String, String, Option<String>, Option<String>) =
        sqlx::query_as("SELECT status::text, metadata->>'error', ocr_text, summary FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert!(error.contains("finance.xlsx\" is incomplete"), "{error}");
    assert!(error.contains("Unreadable sheets: \"Actuals\""), "{error}");
    assert_eq!((text, summary), (None, None));
    let (status, job_error, result_ref): (String, String, Option<String>) =
        sqlx::query_as("SELECT status, error, result_ref FROM background_jobs WHERE id = $1::uuid")
            .bind(job_id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        (status.as_str(), job_error, result_ref),
        ("error", error, None)
    );
    let (backlog, indexed): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM index_backlog WHERE kind = 'document' AND source_id = $1),
                EXISTS(SELECT 1 FROM embeddings WHERE source_id = 'doc:' || $1)",
    )
    .bind(id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((backlog, indexed), (false, false));
    assert!(file.is_file());
    drop(pg);
}

#[tokio::test]
async fn spreadsheet_knowledge_hits_keep_their_worksheet() {
    use octipus_tools::{ToolContext, call, knowledge::Knowledge};
    use serde_json::json;

    let w = crate::protection_policy::pg_tests::World::start().await;
    w.exec(&format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'd')"
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("finance.xlsx");
    std::fs::write(&source, super::tests::finance_workbook(true)).unwrap();
    doc(
        &w.db,
        source.to_str().unwrap(),
        "application/octet-stream",
        "finance.xlsx",
    )
    .await;
    let note = dir.path().join("memo.md");
    std::fs::write(&note, "## Memo\n\nMarketing notes.").unwrap();
    doc(&w.db, note.to_str().unwrap(), "text/markdown", "memo.md").await;
    w.exec("UPDATE documents SET protection_level = 1").await;
    drain(&w.state, &w.db).await.unwrap();

    let knowledge = Knowledge::new(w.db.clone(), dir.path().to_owned(), true);
    tokio::task::spawn_blocking(move || {
        let ctx = ToolContext {
            user_id: USER.into(),
            ..ToolContext::default()
        };
        let run = |name, args: serde_json::Value| {
            call(&knowledge, name, args.as_object().unwrap(), &ctx).unwrap()
        };
        let search = run(
            "search_knowledge",
            json!({"query": "Marketing", "mode": "keyword"}),
        );
        let hits = search["results"].as_array().unwrap();
        let actuals = json!(["Workbook: \"finance.xlsx\"", "Sheet: \"Actuals\""]);
        let hit = hits
            .iter()
            .find(|hit| hit["sectionPath"] == actuals)
            .unwrap();
        assert_eq!(hit["filePath"], "finance.xlsx");
        let content = run("read_knowledge", json!({"id": hit["id"]}));
        assert_eq!(content["sectionPath"], actuals);
        assert!(
            content["content"]
                .as_str()
                .unwrap()
                .contains("| 5 | Marketing | 12000 |")
        );
        let memo = hits
            .iter()
            .find(|hit| hit["filePath"] == "memo.md")
            .unwrap();
        assert!(memo.get("sectionPath").is_none());
        assert!(
            run("read_knowledge", json!({"id": memo["id"]}))
                .get("sectionPath")
                .is_none()
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn document_completion_records_model_id_and_provider_metadata() {
    use axum::{Json, Router, routing::post};
    use octipus_models::registry::ModelRegistry;
    use serde_json::{Value, json};

    let (pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1::uuid, 'd', 'd@example.test')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint)
         VALUES ('document alias', 'custom-openai', 'document-model', $1)",
    )
    .bind(endpoint)
    .execute(&db)
    .await
    .unwrap();
    let row = ModelRegistry::new(db.clone())
        .get_all_models()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.model_id == "document-model")
        .unwrap();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({
                "id": "document-call",
                "model": "actual-document-model",
                "choices": [{"message": {"role": "assistant", "content": "other"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let completed = super::complete(
        &state,
        &row,
        "Classify",
        "fixture".into(),
        0.1,
        20,
        USER,
        &Content::unprotected(),
    )
    .await;
    server.abort();
    assert_eq!(completed.unwrap(), "other");

    let (model, metadata): (String, String) =
        sqlx::query_as("SELECT model_name, metadata::text FROM cost_log WHERE user_id = $1::uuid")
            .bind(USER)
            .fetch_one(&db)
            .await
            .unwrap();
    let metadata: Value = serde_json::from_str(&metadata).unwrap();
    assert_eq!(model, "document-model");
    for (key, value) in [
        ("provider", json!("custom-openai")),
        ("actualModel", json!("actual-document-model")),
        ("requestId", json!("document-call")),
        ("reasoningTokens", json!(0)),
        ("incomplete", json!(false)),
        ("unattributed", json!(false)),
    ] {
        assert_eq!(metadata[key], value, "{key}");
    }
    drop(pg);
}

/// KI #67: the `documents.categorize` decision site is asked first and its
/// label files the document (Node's live `preferDecision`); no chat model is
/// configured, so the LLM classifier could only have answered `other`.
#[tokio::test]
async fn the_decision_model_categorises_documents_first() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};

    let (pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1::uuid, 'd', 'd@example.test')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    // Ollama's decision stand-in: `/api/show` marks the model local, `/api/chat`
    // answers the letter the prompt gives to the invoices criterion.
    let app = Router::new()
        .route(
            "/api/show",
            post(|| async { Json(json!({"model_info": {}})) }),
        )
        .route(
            "/api/chat",
            post(|Json(body): Json<Value>| async move {
                let user = body["messages"][1]["content"].as_str().unwrap_or_default();
                let letter = user
                    .lines()
                    .find(|l| l.ends_with("= invoices: a bill requesting payment"))
                    .and_then(|l| l.split(' ').next())
                    .unwrap_or("Z")
                    .to_owned();
                Json(json!({"message": {"role": "assistant", "content": letter},
                    "logprobs": [{"token": letter, "logprob": 0.99_f64.ln(), "top_logprobs": [
                        {"token": letter, "logprob": 0.99_f64.ln()}]}]}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, topic_roles)
         VALUES ('decider', 'ollama', 'decide-model', $1, '{}'::jsonb, true, ARRAY['decision'], '{\"decision\": \"primary\"}')",
    )
    .bind(&endpoint)
    .execute(&db)
    .await
    .unwrap();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let dir = tempfile::tempdir().unwrap();
    let inbox = dir.path().join("uncategorized");
    std::fs::create_dir_all(&inbox).unwrap();
    let file = inbox.join("bill.txt");
    std::fs::write(&file, "Invoice 2026-17: please pay EUR 120 by Friday.").unwrap();
    let (id, _) = doc(&db, file.to_str().unwrap(), "text/plain", "bill.txt").await;

    drain(&state, &db).await.unwrap();

    let category: Option<String> =
        sqlx::query_scalar("SELECT category FROM documents WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(category.as_deref(), Some("invoices"));
    assert!(dir.path().join("invoices").join("bill.txt").exists());
    drop(pg);
}

/// A document at 3-4, an unclassified one included, is sorted, summarized and
/// indexed by local models. Without one it fails with the reason, once.
#[tokio::test]
async fn protected_documents_are_read_by_local_models_or_fail_with_the_reason() {
    use crate::protection_policy::pg_tests::World;
    let w = World::start().await;
    w.exec(&format!(
        "DELETE FROM model_config WHERE name = 'decider';
         INSERT INTO users (id, username) VALUES ('{USER}', 'd')"
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let run = async |marker: &str, level: Option<i16>| {
        let file = dir.path().join(format!("{marker}.txt"));
        std::fs::write(
            &file,
            format!("{marker} report. {}", "Some words. ".repeat(40)),
        )
        .unwrap();
        let (id, _) = doc(&w.db, file.to_str().unwrap(), "text/plain", "r.txt").await;
        sqlx::query("UPDATE documents SET protection_level = $2 WHERE id = $1::uuid")
            .bind(&id)
            .bind(level)
            .execute(&w.db)
            .await
            .unwrap();
        drain(&w.state, &w.db).await.unwrap();
        sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT status::text, metadata->>'error' FROM documents WHERE id = $1::uuid",
        )
        .bind(&id)
        .fetch_one(&w.db)
        .await
        .unwrap()
    };
    let level_one = run("DOC-PUBLIC", Some(1)).await;
    assert_eq!(level_one.0, "completed", "{level_one:?}");
    assert_eq!(w.models.readers("DOC-PUBLIC"), ["embedder", "remote-chat"]);

    // The embedder is remote: read and sorted here, and searchable once a local
    // one is bound.
    let waiting = async || {
        sqlx::query_scalar::<_, String>(
            "SELECT d.ocr_text || coalesce(d.summary, '-') || d.category || b.last_error
               FROM index_backlog b JOIN documents d ON d.id::text = b.source_id WHERE b.attempts = 0",
        )
        .fetch_all(&w.db)
        .await
        .unwrap()
    };
    let (status, why) = run("DOC-UNCLEAR", None).await;
    assert_eq!((status.as_str(), why), ("completed", None));
    assert_eq!(w.models.readers("DOC-UNCLEAR"), ["local-chat"]);
    let kept = waiting().await;
    assert_eq!(kept.len(), 1);
    assert!(kept[0].starts_with("DOC-UNCLEAR report."), "{kept:?}");
    assert!(kept[0].contains("protection level 4"), "{kept:?}");

    w.exec("UPDATE model_config SET metadata = '{}' WHERE name = 'embedder'")
        .await;
    let caught_up = crate::boot_workers::run_index_backlog(&w.db, 25)
        .await
        .unwrap();
    assert_eq!(caught_up.indexed, 1);
    assert_eq!(waiting().await, Vec::<String>::new());
    assert_eq!(w.models.readers("DOC-UNCLEAR"), ["embedder", "local-chat"]);
    let done = run("DOC-LOCAL", Some(3)).await;
    assert_eq!(done.0, "completed", "{done:?}");
    assert_eq!(w.models.readers("DOC-LOCAL"), ["embedder", "local-chat"]);

    w.exec("UPDATE model_config SET is_enabled = false WHERE name = 'local-chat'")
        .await;
    let (status, why) = run("DOC-NOBODY", Some(3)).await;
    assert_eq!(status, "failed");
    let why = why.unwrap_or_default();
    assert!(why.contains("protection level 3"), "{why}");
    drain(&w.state, &w.db).await.unwrap();
    assert_eq!(w.models.readers("DOC-NOBODY"), Vec::<String>::new());
}

/// Somebody classifies a document while it is worked on: every call after that
/// follows the new level, the pages of a scan included.
#[tokio::test]
async fn a_level_raised_during_the_work_counts_from_the_next_call() {
    use crate::protection_policy::pg_tests::World;
    let w = World::start().await;
    // The first call is logged, and with that the document rises.
    w.exec(&format!(
        "DELETE FROM model_config WHERE name = 'decider';
         INSERT INTO users (id, username) VALUES ('{USER}', 'd');
         CREATE FUNCTION rise() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN UPDATE documents SET protection_level = 3; RETURN NEW; END $$;
         CREATE TRIGGER rise AFTER INSERT ON cost_log FOR EACH ROW EXECUTE FUNCTION rise()"
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.txt");
    std::fs::write(
        &file,
        format!("DOC-RISES report. {}", "Some words. ".repeat(40)),
    )
    .unwrap();
    let (id, _) = doc(&w.db, file.to_str().unwrap(), "text/plain", "r.txt").await;
    w.exec("UPDATE documents SET protection_level = 1").await;
    drain(&w.state, &w.db).await.unwrap();
    assert_eq!(w.models.readers("DOC-RISES"), ["local-chat", "remote-chat"]);

    // A page of a scan, before and after.
    let host = crate::install_host::InstallHost::load(&w.state)
        .await
        .unwrap();
    let row = octipus_models::image_lane::ModelRow {
        name: "remote-chat".into(),
        provider: "custom-openai".into(),
        model_id: "remote-chat".into(),
        ..Default::default()
    };
    w.exec("UPDATE documents SET protection_level = 1").await;
    let gate = super::Gate::load(&w.state, &w.db, Content::of_document(&id)).await;
    assert!(gate.admits_name("remote-chat").await);
    w.exec("UPDATE documents SET protection_level = 3").await;
    let page = super::vision(&host, &gate, &row, "Read", b"x", "image/png", USER).await;
    let why = page.unwrap_err();
    assert!(why.contains("protection level 3"), "{why}");
}

/// The document is done and noted as not indexed yet in one step, so that a
/// restart before the index is written loses nothing; the note goes with it.
#[tokio::test]
async fn a_finished_document_is_recorded_until_it_is_indexed() {
    use crate::protection_policy::pg_tests::World;
    let w = World::start().await;
    // What is there at the moment the document is done: looked up at the commit.
    w.exec(&format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'd');
         CREATE TABLE probe (recorded bigint);
         CREATE FUNCTION probe() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             INSERT INTO probe SELECT count(*) FROM index_backlog WHERE source_id = NEW.id::text;
             RETURN NULL;
           END $$;
         CREATE CONSTRAINT TRIGGER probe AFTER UPDATE ON documents DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW WHEN (NEW.status = 'completed') EXECUTE FUNCTION probe()"
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.txt");
    std::fs::write(&file, "A short report.").unwrap();
    doc(&w.db, file.to_str().unwrap(), "text/plain", "r.txt").await;
    w.exec("UPDATE documents SET protection_level = 1").await;
    drain(&w.state, &w.db).await.unwrap();
    let counts: (Vec<i64>, i64, i64) = sqlx::query_as(
        "SELECT (SELECT array_agg(recorded) FROM probe), (SELECT count(*) FROM index_backlog),
                (SELECT count(*) FROM embeddings WHERE source_id LIKE 'doc:%')",
    )
    .fetch_one(&w.db)
    .await
    .unwrap();
    assert_eq!(counts, (vec![1], 0, 1));
}

/// The catch-up leaves the document the worker is on to the worker.
#[tokio::test]
async fn the_catch_up_skips_the_document_the_worker_is_on() {
    use crate::boot_workers::{BacklogTotals, run_index_backlog};
    use crate::protection_policy::pg_tests::World;
    let w = World::start().await;
    w.exec(&format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'd')"
    ))
    .await;
    let (id, _) = doc(&w.db, "/x", "text/plain", "r.txt").await;
    w.exec(&format!(
        "UPDATE documents SET status = 'completed', ocr_text = 'WORKED-ON words', protection_level = 1;
         INSERT INTO index_backlog (kind, source_id, owner_user_id, purpose)
           VALUES ('document', '{id}', '{USER}', 'document')"
    ))
    .await;
    *super::CURRENT.lock().unwrap() = Some(id);
    let done = run_index_backlog(&w.db, 25).await.unwrap();
    assert_eq!(done, BacklogTotals::default());
    assert_eq!(w.models.readers("WORKED-ON"), Vec::<String>::new());
    *super::CURRENT.lock().unwrap() = None;
    let done = run_index_backlog(&w.db, 25).await.unwrap();
    assert_eq!(done.indexed, 1);
}

/// Read again while no embedding model may see it: the passages it no longer
/// has leave the search index, those of an unchanged text stay.
#[tokio::test]
async fn old_text_of_a_refused_document_leaves_the_index() {
    use crate::protection_policy::pg_tests::World;
    let w = World::start().await;
    w.exec(&format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'd')"
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.txt");
    std::fs::write(&file, "The first text.").unwrap();
    let (id, _) = doc(&w.db, file.to_str().unwrap(), "text/plain", "r.txt").await;
    let read = async |text: &str, level: i16| {
        let path: String = sqlx::query_scalar("SELECT storage_path FROM documents")
            .fetch_one(&w.db)
            .await
            .unwrap();
        std::fs::write(path, text).unwrap();
        w.exec(&format!(
            "UPDATE documents SET protection_level = {level}, status = 'queued';
             DELETE FROM background_jobs;
             INSERT INTO background_jobs (kind, user_id, title, payload)
               VALUES ('document', '{USER}', 'r', jsonb_build_object('documentId', '{id}'))"
        ))
        .await;
        drain(&w.state, &w.db).await.unwrap();
        sqlx::query_as::<_, (String, Vec<String>, i64)>(
            "SELECT ocr_text, ARRAY(SELECT content FROM embeddings WHERE source_id = 'doc:' || d.id),
                    (SELECT count(*) FROM index_backlog) FROM documents d",
        )
        .fetch_one(&w.db)
        .await
        .unwrap()
    };
    let (first, second) = ("The first text.", "The second text.");
    let indexed = vec![first.to_owned()];
    assert_eq!(read(first, 1).await, (first.into(), indexed.clone(), 0));
    assert_eq!(read(first, 3).await, (first.into(), indexed, 1));
    assert_eq!(read(second, 3).await, (second.into(), vec![], 1));
}
