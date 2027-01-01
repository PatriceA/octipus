//! Indexing parity: the chunkers cut fixture and generated documents where
//! Node cuts them, and `index_text` (with abstracts), `ancestor_headings`
//! and `has_readable_rows` leave and read the same rows as Node's
//! `EmbeddingService`. `fixtures/rag-chunks.json` and
//! `fixtures/node-answers/rag-index.json` hold the answers, recorded from the
//! old Node backend. Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use crate::saved;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use common::{Pg, repo_root};
use octipus_rag::{
    EmbeddingModel, IndexRequest, KnowledgeOwner, KnowledgeScope, ancestor_headings,
    chunk_markdown, chunk_text, generate_abstracts, has_readable_rows, index_text, is_code_file,
    looks_like_markdown,
};
use serde_json::{Map, Value, json};
use sha1::Digest as _;
use sqlx::{PgPool, Row};

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W_PERSONAL: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const W_SPACE: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const NOTE_ARCHIVED: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const DOC: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const REPO: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rag-chunks.json")
}

/// Hand-written documents, each aimed at one rule of the chunkers.
fn documents() -> Vec<(String, Option<&'static str>)> {
    let para = |c: char, n: usize| c.to_string().repeat(n);
    let sentences = (0..60)
        .map(|i| format!("Sentence number {i} explains one more detail of the invoice run"))
        .collect::<Vec<_>>();
    let rows = (0..80)
        .map(|i| format!("| {i} | customer {i} | {} |", i * 17))
        .collect::<Vec<_>>()
        .join("\n");
    let table = format!("| id | name | amount |\n|:---|----|---:|\n{rows}");
    let wide_header = format!(
        "| {} |\n|---|\n| x |\n| {} |",
        para('h', 300),
        para('v', 900)
    );
    let long_row = format!(
        "| a | b |\n|---|---|\n| 1 | {} |\n| 2 | short |",
        "word ".repeat(400)
    );
    vec![
        ("# Title\n\nIntro paragraph.\n\n## Section A\n\nBody of A.\n\n## Section B\n\nBody of B.\n".into(), None),
        ("Preamble before any heading.\n\n# A\n\n## B\n\n### C\n\nbody-c\n\n# D\n\n## E ##\n\ne body\n#### Deep\ndeep body".into(), None),
        ("# Fence\n\n```bash\n# not a heading\necho hi\n```\n\nafter fence\n\n  ```\nunclosed fence # x\n# still code".into(), None),
        ("#  \nempty title body\n# \nnot heading\n####### seven\n#\tTab title\n#\u{a0}Nbsp title\u{3000}\nbody\r\n## CRLF heading\r\nline\rlone cr\n# a\u{2028}b\nend".into(), None),
        (format!("# Long section\n\n{}\n\n{}\n\n{}", sentences[..20].join(". "), para('p', 700), sentences.join("? ")), None),
        (format!("## Table\n\n{table}\n\nAfter the table."), None),
        (format!("# Wide\n\n{wide_header}\n\n# Row\n\n{long_row}"), None),
        (format!("# Astral\n\nx{}", "😀".repeat(1500)), None),
        (format!("# Spaces\n\n{}", "lorem ipsum dolor ".repeat(150)), None),
        (format!("# NoBreak\n\n{}", para('z', 2600)), None),
        (format!("{}\n\n\n\n{}\n\n{}", sentences.join("; "), para('q', 300), sentences[..30].join("! ")), None),
        ("short flat text".into(), None),
        (String::new(), None),
        ("   \n\n  ".into(), None),
        ("plain words without headings".into(), Some("notes/readme.MDX")),
        ("#hashtag is not a heading".into(), Some("src/lib.rs")),
        ("# Heading\nbody".into(), Some("Dockerfile")),
        ("x".into(), Some(".bashrc")),
        ("x".into(), Some("dir.ts/")),
        ("x".into(), Some("C:\\work\\Makefile")),
        (format!("\n\n{}\n\n\n{}", para('a', 999), para('b', 2)), None),
        (format!("{}\n\n{}", "é".repeat(998), "ü".repeat(5)), None),
    ]
}

/// Deterministic generated documents: random mixes of every token the
/// chunkers react to, a few thousand characters each.
fn generated() -> Vec<String> {
    const TOKENS: &[&str] = &[
        "word",
        "invoice",
        "payment",
        "😀",
        "é",
        ". ",
        "? ",
        "! ",
        "; ",
        " ",
        " ",
        " ",
        "\n",
        "\n\n",
        "\n\n\n",
        "\r\n",
        "\r",
        "\u{2028}",
        "\u{a0}",
        "\u{feff}",
        "\t",
        "\n# Heading\n",
        "\n## Sub ##\n",
        "\n### Deep\n",
        "\n#  \n",
        "\n####### seven\n",
        "\n```\n",
        "\n| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n",
        "|",
        "-",
        "#",
    ];
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    (0..40)
        .map(|_| {
            let mut doc = String::new();
            let n = 200 + next() % 2500;
            for _ in 0..n {
                let r = next();
                if r % 97 == 0 {
                    doc.push_str(&"y".repeat(usize::try_from(r % 1500).unwrap()));
                } else {
                    doc.push_str(TOKENS[usize::try_from(r % TOKENS.len() as u64).unwrap()]);
                }
            }
            doc
        })
        .collect()
}

/// The crate's answer to a `chunks` op, in the saved shape.
fn rust_chunks(content: &str, path: Option<&str>) -> Value {
    let structural: Vec<Value> = chunk_markdown(content)
        .into_iter()
        .map(|c| {
            json!({ "content": c.content, "headingLevel": c.heading_level,
                "sectionPath": c.section_path, "parentIndex": c.parent_index })
        })
        .collect();
    json!({
        "looksLikeMarkdown": looks_like_markdown(content, path),
        "structural": structural,
        "flat": chunk_text(content, octipus_rag::SOFT_MAX_CHARS),
        "isCode": path.map(is_code_file),
    })
}

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::migrated();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, pool)
}

/// `chunks` with one short SHA-1 per chunk, so a difference names its chunk.
fn digest(chunks: &Value) -> Value {
    let sha1 = |text: String| -> Value {
        let hex = sha1::Sha1::digest(text.as_bytes());
        hex.iter()
            .take(6)
            .fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            })
            .into()
    };
    let structural: Vec<Value> = chunks["structural"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            sha1(
                json!([
                    c["content"],
                    c["headingLevel"],
                    c["sectionPath"],
                    c["parentIndex"]
                ])
                .to_string(),
            )
        })
        .collect();
    let flat: Vec<Value> = chunks["flat"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| sha1(c.as_str().unwrap().to_owned()))
        .collect();
    json!({ "looksLikeMarkdown": chunks["looksLikeMarkdown"], "structural": structural.into_iter().collect::<Value>(), "flat": flat })
}

/// Generated documents are cut where Node cut them.
#[tokio::test]
async fn generated_chunk_boundaries_match_node() {
    let docs = generated();
    let want = saved::saved("rag-index", "generated documents");
    assert_eq!(want.as_array().unwrap().len(), docs.len());
    for (i, content) in docs.iter().enumerate() {
        assert_eq!(
            digest(&rust_chunks(content, None)),
            want[i],
            "generated document {i}: {content:?}"
        );
    }
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture()).expect("fixtures/rag-chunks.json");
    serde_json::from_str(&text).unwrap()
}

/// The crate alone against Node's recorded chunking, and
/// the fixture still exercises soft splits, tables, fences and astral cuts.
#[test]
fn chunk_boundaries_match_the_recorded_fixture() {
    let want = recorded();
    let docs = documents();
    assert_eq!(want.as_array().unwrap().len(), docs.len());
    for (i, (content, path)) in docs.iter().enumerate() {
        assert_eq!(
            rust_chunks(content, *path),
            want[i],
            "document {i} differs from the fixture"
        );
    }
    let structural = |i: usize| want[i]["structural"].as_array().unwrap().clone();
    assert!(structural(4).len() >= 4, "long section is soft-split");
    assert!(
        structural(5)
            .iter()
            .skip(1)
            .filter(|c| c["content"].as_str().unwrap().starts_with("| id |"))
            .count()
            >= 2,
        "table header repeats"
    );
    assert!(
        structural(7)
            .iter()
            .any(|c| c["content"].as_str().unwrap().contains('\u{fffd}')),
        "astral cut lands mid-pair"
    );
    assert!(
        structural(2)[0]["content"]
            .as_str()
            .unwrap()
            .contains("# not a heading"),
        "fence kept whole"
    );
}

fn embedder(
    fail: Vec<usize>,
) -> impl FnOnce(Vec<String>) -> std::future::Ready<Vec<Result<Vec<f64>, String>>> {
    move |texts| {
        #[allow(clippy::cast_precision_loss)]
        let out = (0..texts.len())
            .map(|i| {
                if fail.contains(&i) {
                    Err("fake failure".to_owned())
                } else {
                    Ok(vec![1.0, (i + 1) as f64, 0.5, 0.25])
                }
            })
            .collect();
        std::future::ready(out)
    }
}

/// The `background` model of these tests (`generate_abstracts` hands it an owned text).
#[allow(clippy::needless_pass_by_value)]
fn summarize(x: String) -> std::future::Ready<Result<String, String>> {
    std::future::ready(Ok(format!("S{}:{x}{x}", x.encode_utf16().count())))
}

fn owner(v: &Value) -> KnowledgeOwner {
    if v.get("product").is_some() {
        return KnowledgeOwner::Product;
    }
    KnowledgeOwner::User {
        owner_user_id: v["ownerUserId"].as_str().unwrap().into(),
        workspace_id: v["workspaceId"].as_str().map(Into::into),
    }
}

fn scope(v: &Value) -> KnowledgeScope {
    match v["kind"].as_str().unwrap() {
        "install" => KnowledgeScope::Install,
        "space" => KnowledgeScope::Space {
            workspace_id: v["workspaceId"].as_str().unwrap().into(),
            guest: None,
        },
        _ => KnowledgeScope::Personal {
            user_id: v["userId"].as_str().unwrap().into(),
            workspace_id: v["workspaceId"].as_str().map(Into::into),
        },
    }
}

/// The crate's answer to an `index` op: `index_text`, then its abstracts.
async fn rust_index(db: &PgPool, op: &Value) -> Value {
    let metadata: Option<Map<String, Value>> =
        op.get("metadata").and_then(|m| m.as_object().cloned());
    let req = IndexRequest {
        owner: &owner(&op["owner"]),
        purpose: op["purpose"].as_str().unwrap(),
        source_id: op["sourceId"].as_str().unwrap(),
        content: op["content"].as_str().unwrap(),
        metadata: metadata.as_ref(),
        document_id: op["documentId"].as_str(),
        repo_id: op["repoId"].as_str(),
    };
    let model = EmbeddingModel {
        model_id: "fake-embedding".into(),
        document_prefix: op["prefixes"]["document"]
            .as_str()
            .unwrap_or_default()
            .into(),
        query_prefix: op["prefixes"]["query"].as_str().unwrap_or_default().into(),
    };
    let fail: Vec<usize> = op["failChunks"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| usize::try_from(x.as_u64().unwrap()).unwrap())
                .collect()
        })
        .unwrap_or_default();
    match index_text(db, &req, &model, embedder(fail)).await {
        Ok(indexed) => {
            generate_abstracts(db, &indexed, summarize).await;
            json!({ "stored": indexed.ids.len() })
        }
        Err(e) => json!({ "error": e.to_string() }),
    }
}

fn index_ops() -> Vec<Value> {
    let personal = json!({ "ownerUserId": U1, "workspaceId": W_PERSONAL });
    let guide = format!(
        "Guide preamble.\n\n# Guide\n\nShort intro.\n\n## Install\n\n{}\n\n## Usage\n\n### Flags\n\n{}\n\n### Empty\n\n## Tail\n\nTail body.",
        "Install step explained in detail. ".repeat(40),
        "Flag text 😀 with emoji. ".repeat(12),
    );
    let flat = (0..40)
        .map(|i| format!("Flat paragraph {i} about the payment run and its many retries."))
        .collect::<Vec<_>>()
        .join("\n\n");
    let repeated =
        vec!["Same paragraph repeated to collide on the dedup key. ".repeat(12); 3].join("\n\n");
    vec![
        json!({ "fn": "index", "owner": personal, "purpose": "document", "sourceId": "/docs/guide.md", "content": guide,
            "metadata": { "filePath": "/docs/guide.md", "title": "Guide", "chunkIndex": 99 }, "documentId": DOC, "repoId": REPO,
            "prefixes": { "document": "search_document: ", "query": "search_query: " } }),
        // Re-indexing unchanged content refreshes the same rows.
        json!({ "fn": "index", "owner": personal, "purpose": "document", "sourceId": "/docs/guide.md", "content": guide,
            "metadata": { "filePath": "/docs/guide.md", "title": "Guide v2" }, "documentId": DOC }),
        json!({ "fn": "index", "owner": { "product": true }, "purpose": "document", "sourceId": "docs/flat.txt", "content": flat,
            "metadata": { "source": "octipus-docs" } }),
        json!({ "fn": "index", "owner": { "ownerUserId": U1, "workspaceId": null }, "purpose": "knowledge_artifact", "sourceId": "dup", "content": repeated }),
        json!({ "fn": "index", "owner": personal, "purpose": "note", "sourceId": "note:structured-partial", "content": guide, "failChunks": [1] }),
        json!({ "fn": "index", "owner": personal, "purpose": "note", "sourceId": "note:all-fail", "content": flat, "failChunks": [0, 1, 2, 3] }),
        json!({ "fn": "index", "owner": personal, "purpose": "code", "sourceId": "src/main.rs", "content": "fn main() {}",
            "metadata": { "filePath": "src/main.rs" } }),
        json!({ "fn": "index", "owner": personal, "purpose": "code", "sourceId": "src/lib.rs", "content": "x" }),
        json!({ "fn": "index", "owner": personal, "purpose": "message", "sourceId": "chat:empty", "content": "" }),
        json!({ "fn": "index", "owner": { "ownerUserId": U2, "workspaceId": null }, "purpose": "note",
            "sourceId": format!("note:{NOTE_ARCHIVED}"), "content": "Archived note body." }),
        json!({ "fn": "index", "owner": { "ownerUserId": U1, "workspaceId": W_SPACE }, "purpose": "note", "sourceId": "note:space", "content": "# Space\n\nSpace note." }),
        // Cut inside a surrogate pair: Node's lone surrogate is stored as U+FFFD.
        json!({ "fn": "index", "owner": personal, "purpose": "document", "sourceId": "astral", "content": format!("# Astral\n\nx{}", "😀".repeat(1500)) }),
    ]
}

/// The flat-path partial failure, compared apart (see `index_rows_match_node`).
fn flat_partial_op() -> Value {
    let flat = (0..40)
        .map(|i| format!("Partial paragraph {i} about the payment run and its many retries."))
        .collect::<Vec<_>>()
        .join("\n\n");
    json!({ "fn": "index", "owner": { "ownerUserId": U1, "workspaceId": null }, "purpose": "document", "sourceId": "flat-partial", "content": flat, "failChunks": [0] })
}

async fn seed(db: &PgPool) {
    for sql in [
        format!(
            "INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test'), ('{U2}', 'u2', 'u2@example.test')"
        ),
        format!(
            "INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W_PERSONAL}', '{U1}', 'personal', 'P', 'p', '/w/p'), ('{W_SPACE}', NULL, 'shared', 'S', 's', '/w/s')"
        ),
        format!(
            "INSERT INTO notes (id, user_id, workspace_id, slug, title, body_sha256, archived_at) VALUES ('{NOTE_ARCHIVED}', '{U2}', NULL, 'old', 'Old', 'x', now())"
        ),
        format!(
            "INSERT INTO documents (id, user_id, filename, original_name, mime_type, size, storage_path) VALUES ('{DOC}', '{U1}', 'guide.md', 'guide.md', 'text/markdown', 1, '/d/guide.md')"
        ),
        format!(
            "INSERT INTO workspace_repos (id, user_id, name, root_path) VALUES ('{REPO}', '{U1}', 'repo', '/r')"
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(db)
            .await
            .unwrap();
    }
}

/// Every stored column but ids and times, in chunk order; the parent as
/// its `chunkIndex`. Rows whose `last_verified_at` is unset are flagged.
async fn snapshot(db: &PgPool) -> Value {
    let rows = sqlx::query(
        "SELECT e.source_id, e.content, e.purpose, e.user_id::text AS user_id, e.workspace_id::text AS workspace_id,
             e.repo_id::text AS repo_id, e.doc_id::text AS doc_id, e.metadata::text AS metadata, e.model,
             e.embedding_version, e.content_sha256, e.embedding::text AS embedding, e.section_path,
             e.heading_level, e.abstract, e.overview, e.access_count,
             (SELECT p.metadata->>'chunkIndex' FROM embeddings p WHERE p.id = e.parent_chunk_id) AS parent,
             e.parent_chunk_id IS NOT NULL AS has_parent, e.last_verified_at IS NOT NULL AS verified
         FROM embeddings e ORDER BY e.source_id, (e.metadata->>'chunkIndex')::int",
    )
    .fetch_all(db)
    .await
    .unwrap();
    Value::Array(
        rows.iter()
            .map(|r| {
                let metadata: String = r.get("metadata");
                json!({
                    "sourceId": r.get::<String, _>("source_id"),
                    "content": r.get::<String, _>("content"),
                    "purpose": r.get::<String, _>("purpose"),
                    "userId": r.get::<Option<String>, _>("user_id"),
                    "workspaceId": r.get::<Option<String>, _>("workspace_id"),
                    "repoId": r.get::<Option<String>, _>("repo_id"),
                    "docId": r.get::<Option<String>, _>("doc_id"),
                    "metadata": serde_json::from_str::<Value>(&metadata).unwrap(),
                    "model": r.get::<String, _>("model"),
                    "embeddingVersion": r.get::<String, _>("embedding_version"),
                    "contentSha256": r.get::<String, _>("content_sha256"),
                    "embedding": r.get::<String, _>("embedding"),
                    "sectionPath": r.get::<Option<Vec<String>>, _>("section_path"),
                    "headingLevel": r.get::<Option<i16>, _>("heading_level"),
                    "abstract": r.get::<Option<String>, _>("abstract"),
                    "overview": r.get::<Option<String>, _>("overview"),
                    "accessCount": r.get::<i32, _>("access_count"),
                    "parent": r.get::<Option<String>, _>("parent"),
                    "hasParent": r.get::<bool, _>("has_parent"),
                    "verified": r.get::<bool, _>("verified"),
                })
            })
            .collect(),
    )
}

/// Row ids by where the row is: `<source>#<chunk index>`.
async fn row_names(db: &PgPool) -> HashMap<String, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, source_id || '#' || (metadata->>'chunkIndex') FROM embeddings",
    )
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter().collect()
}

/// The reads, over whatever rows `index_ops` left: chunks by their name.
fn reads() -> Vec<Value> {
    let u1 = json!({ "kind": "personal", "userId": U1, "workspaceId": W_PERSONAL });
    let u1_user = json!({ "kind": "personal", "userId": U1, "workspaceId": null });
    let u2 = json!({ "kind": "personal", "userId": U2, "workspaceId": null });
    let install = json!({ "kind": "install" });
    let space = json!({ "kind": "space", "workspaceId": W_SPACE });
    let mut reads = Vec::new();
    for knowledge in [&u1, &u2, &install, &space] {
        for chunk in ["deepest", "overflow", "flat", "missing"] {
            reads.push(json!({ "fn": "ancestors", "knowledge": knowledge, "chunkId": chunk }));
        }
    }
    for (knowledge, purposes, exclude) in [
        (&u1, json!(["document"]), false),
        (&u1_user, json!(["knowledge_artifact"]), false),
        (&u2, json!(["note"]), false),
        (&u2, json!(["document"]), false),
        (&u2, json!(["document"]), true),
        (&u1, json!([]), false),
        (&install, json!(["note", "message"]), true),
        (&space, json!(["note"]), true),
        (&space, json!(["lesson"]), false),
    ] {
        reads.push(json!({ "fn": "hasReadable", "knowledge": knowledge, "purposes": purposes, "excludeProductDocs": exclude }));
    }
    reads
}

/// `reads` with each chunk's name replaced by its id in `db`.
async fn with_chunk_ids(db: &PgPool, mut reads: Vec<Value>) -> Vec<Value> {
    let mut ids = HashMap::from([("missing", "99999999-9999-4999-8999-999999999999".to_owned())]);
    for (name, filter) in [
        (
            "deepest",
            "source_id = '/docs/guide.md' AND section_path = '{Guide,Usage,Flags}'",
        ),
        (
            "overflow",
            "source_id = '/docs/guide.md' AND heading_level = 0 AND parent_chunk_id IS NOT NULL",
        ),
        ("flat", "source_id = 'docs/flat.txt'"),
    ] {
        let id: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id::text FROM embeddings WHERE {filter} ORDER BY (metadata->>'chunkIndex')::int LIMIT 1"
        )))
        .fetch_one(db)
        .await
        .unwrap();
        ids.insert(name, id);
    }
    for op in &mut reads {
        if let Some(name) = op["chunkId"].as_str() {
            op["chunkId"] = ids[name].clone().into();
        }
    }
    reads
}

/// Ancestors' ids by their row's name.
fn name_rows(mut read: Value, names: &HashMap<String, String>) -> Value {
    for row in read.as_array_mut().into_iter().flatten() {
        row["id"] = names[row["id"].as_str().unwrap()].clone().into();
    }
    read
}

/// The crate's answer to a read.
async fn rust_read(db: &PgPool, op: &Value) -> Value {
    if op["fn"] == "ancestors" {
        let chunk = op["chunkId"].as_str().unwrap();
        return json!(
            ancestor_headings(db, &scope(&op["knowledge"]), chunk)
                .await
                .unwrap()
        );
    }
    let purposes: Vec<String> = serde_json::from_value(op["purposes"].clone()).unwrap();
    let exclude = op["excludeProductDocs"].as_bool().unwrap();
    json!(
        has_readable_rows(db, &scope(&op["knowledge"]), &purposes, exclude)
            .await
            .unwrap()
    )
}

/// The crate indexes the documents into the rows Node wrote (content, owner,
/// metadata, structure links, versions, vectors, abstracts) and answers the
/// same; `ancestor_headings` and `has_readable_rows` read them as Node did.
#[tokio::test]
async fn index_rows_match_node() {
    let (_pg, db) = migrated().await;
    seed(&db).await;
    let ops = index_ops();
    let mut results = Vec::new();
    for op in &ops {
        results.push(rust_index(&db, op).await);
    }
    assert_eq!(
        Value::Array(results.clone()),
        saved::saved("rag-index", "results"),
        "index results differ"
    );
    let got = snapshot(&db).await;
    let want = saved::saved("rag-index", "rows");
    let (rows, want_rows) = (got.as_array().unwrap(), want.as_array().unwrap());
    for (i, (r, n)) in rows.iter().zip(want_rows).enumerate() {
        assert_eq!(r, n, "row {i} differs from Node");
    }
    assert_eq!(rows.len(), want_rows.len());
    assert!(
        rows.iter()
            .any(|r| r["abstract"].as_str().is_some_and(|a| a.starts_with('S'))),
        "a long chunk was summarised"
    );
    assert!(
        rows.iter().any(|r| r["parent"].is_string()),
        "structure links stored"
    );
    assert!(
        rows.iter().any(|r| !r["hasParent"].as_bool().unwrap()
            && r["headingLevel"] == 2
            && r["sourceId"] == "note:structured-partial"),
        "a failed parent leaves its children unlinked"
    );
    assert_eq!(
        results[6]["error"].as_str().unwrap().split('"').nth(1),
        Some("src/main.rs")
    );

    let names = row_names(&db).await;
    let want = saved::saved("rag-index", "reads");
    let reads = with_chunk_ids(&db, reads()).await;
    assert_eq!(want.as_array().unwrap().len(), reads.len());
    for (i, op) in reads.iter().enumerate() {
        let got = name_rows(rust_read(&db, op).await, &names);
        assert_eq!(got, want[i], "read {i} differs from Node: {op}");
    }
    // Flags skips the body-less Usage up to Guide; the overflow piece sits under Install under Guide.
    assert_eq!(want[0].as_array().unwrap().len(), 1, "{}", want[0]);
    assert_eq!(want[1].as_array().unwrap().len(), 2, "{}", want[1]);
}

/// Flat indexing with a failed first chunk: Node paired the stored ids with
/// the first texts (`chunks.slice(0, storedIds.length)`), so chunk 1 got
/// chunk 0's abstract. The crate pairs each id with its own text (a
/// recorded deviation), so the saved rows leave `abstract` out; every other
/// column equals Node's.
#[tokio::test]
async fn flat_partial_failure_matches_node_except_abstract_pairing() {
    let (_pg, db) = migrated().await;
    seed(&db).await;
    let op = flat_partial_op();
    let take_abstracts = |rows: &mut Value| -> Vec<Value> {
        rows.as_array_mut()
            .unwrap()
            .iter_mut()
            .map(|r| r.as_object_mut().unwrap().remove("abstract").unwrap())
            .collect()
    };
    let want = saved::saved("rag-index", "flat partial failure");
    assert_eq!(rust_index(&db, &op).await, want["result"]);
    let mut rows = snapshot(&db).await;
    let abstracts = take_abstracts(&mut rows);
    assert_eq!(rows, want["rows"]);
    let summary_of = |text: &str| {
        let units: Vec<u16> = format!("S{}:{text}{text}", text.encode_utf16().count())
            .encode_utf16()
            .take(500)
            .collect();
        Value::String(String::from_utf16(&units).unwrap())
    };
    assert!(rows.as_array().unwrap().len() >= 2);
    for (i, row) in rows.as_array().unwrap().iter().enumerate() {
        let own = row["content"].as_str().unwrap();
        assert_eq!(abstracts[i], summary_of(own), "row {i}");
    }
}

/// Abstract cutoffs use UTF-16 units, failures leave existing abstracts intact,
/// and a failed database update must not prevent the next chunk's update.
#[tokio::test]
async fn abstract_boundaries_and_failures_are_isolated() {
    use octipus_rag::Indexed;
    use std::sync::Mutex;

    let (_pg, db) = migrated().await;
    seed(&db).await;
    let texts = vec![
        "a".repeat(199),
        "😀".repeat(100),
        "long ".repeat(500),
        "empty ".repeat(40),
        "error ".repeat(40),
        "after bad id".into(),
    ];
    let mut ids = Vec::new();
    for (i, text) in texts.iter().enumerate() {
        let op = json!({"fn": "index", "owner": {"ownerUserId": U1, "workspaceId": null},
            "purpose": "note", "sourceId": format!("abstract-{i}"), "content": "seed"});
        assert_eq!(rust_index(&db, &op).await, json!({"stored": 1}));
        let id: String = sqlx::query_scalar(
            "UPDATE embeddings SET abstract = 'prior' WHERE source_id = $1 RETURNING id::text",
        )
        .bind(format!("abstract-{i}"))
        .fetch_one(&db)
        .await
        .unwrap();
        // Supply abstract text separately to exercise the exact 2000-unit cutoff.
        assert!(!text.is_empty());
        ids.push(id);
    }
    let mut indexed = Indexed {
        ids: ids.clone(),
        texts: texts.clone(),
    };
    indexed.ids.insert(5, "invalid-uuid".into());
    indexed.texts.insert(5, "bad update".into());
    let calls = Mutex::new(Vec::new());
    generate_abstracts(&db, &indexed, |text| {
        calls.lock().unwrap().push(text.clone());
        std::future::ready(if text.starts_with("empty") {
            Ok(String::new())
        } else if text.starts_with("error") {
            Err("summary provider failed".into())
        } else {
            Ok("😀".repeat(300))
        })
    })
    .await;
    let calls = calls.into_inner().unwrap();
    assert_eq!(
        calls,
        vec![
            texts[1].clone(),
            texts[2][..2000].to_owned(),
            texts[3].clone(),
            texts[4].clone()
        ]
    );
    let expected = [
        "a".repeat(150),
        "😀".repeat(250),
        "😀".repeat(250),
        "prior".into(),
        "prior".into(),
        texts[5].clone(),
    ];
    for (id, want) in ids.iter().zip(expected) {
        let got: String = sqlx::query_scalar("SELECT abstract FROM embeddings WHERE id = $1::uuid")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(got, want);
    }
}

/// The document can go while its text is being embedded.
#[tokio::test]
async fn a_document_deleted_while_it_is_indexed_leaves_nothing() {
    let (_pg, db) = migrated().await;
    seed(&db).await;
    let owner = KnowledgeOwner::User {
        owner_user_id: U1.into(),
        workspace_id: None,
    };
    let req = IndexRequest {
        owner: &owner,
        purpose: "document",
        source_id: "gone",
        content: "# First\n\none\n\n## Second\n\ntwo\n\n## Third\n\nthree",
        metadata: None,
        document_id: Some(DOC),
        repo_id: None,
    };
    let indexed = index_text(&db, &req, &EmbeddingModel::default(), |texts| {
        let db = db.clone();
        async move {
            sqlx::query("DELETE FROM documents WHERE id = $1::uuid")
                .bind(DOC)
                .execute(&db)
                .await
                .unwrap();
            texts.iter().map(|_| Ok(vec![1.0, 0.0])).collect()
        }
    })
    .await
    .unwrap();
    assert!(indexed.ids.is_empty());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM embeddings WHERE source_id = 'gone'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// Providers may return fewer vectors than requested or invalid vectors.
/// Successful later chunks still store; all-failure errors name first failure.
#[tokio::test]
async fn malformed_embedding_batches_do_not_poison_later_writes() {
    let (_pg, db) = migrated().await;
    seed(&db).await;
    let owner = KnowledgeOwner::User {
        owner_user_id: U1.into(),
        workspace_id: None,
    };
    let req = IndexRequest {
        owner: &owner,
        purpose: "note",
        source_id: "batch",
        content: "# First\n\none\n\n# Second\n\ntwo\n\n# Third\n\nthree",
        metadata: None,
        document_id: None,
        repo_id: None,
    };
    let model = EmbeddingModel {
        model_id: "test".into(),
        ..EmbeddingModel::default()
    };
    let indexed = index_text(&db, &req, &model, |texts| {
        assert_eq!(texts.len(), 3);
        std::future::ready(vec![Ok(vec![f64::NAN]), Ok(vec![1.0, 0.0])])
    })
    .await
    .unwrap();
    assert_eq!(indexed.texts, vec!["# Second\n\ntwo"]);
    assert_eq!(indexed.ids.len(), 1);
    let metadata: String =
        sqlx::query_scalar("SELECT metadata::text FROM embeddings WHERE id = $1::uuid")
            .bind(&indexed.ids[0])
            .fetch_one(&db)
            .await
            .unwrap();
    let metadata: Value = serde_json::from_str(&metadata).unwrap();
    assert_eq!(metadata["chunkIndex"], 1);
    assert_eq!(metadata["totalChunks"], 3);
    let err = index_text(&db, &req, &model, |_| std::future::ready(vec![]))
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "Indexing failed for all 3 chunk(s) of note:batch. First error (chunk 0): Embedding provider returned no vector for chunk 0 (model test)"
    );
    let code = IndexRequest {
        purpose: "code",
        ..req
    };
    let err = index_text(&db, &code, &model, |_| async {
        panic!("raw code must never reach provider")
    })
    .await
    .unwrap_err();
    assert!(matches!(err, octipus_rag::Error::CodeFileNotIndexable(_)));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM embeddings")
            .fetch_one(&db)
            .await
            .unwrap(),
        1
    );
}

/// An unreadable intermediate ancestor stops traversal; corrupt cycles are
/// bounded, and malformed ids return errors without poisoning the pool.
#[tokio::test]
async fn ancestor_scope_stops_and_cycles_are_bounded() {
    let (_pg, db) = migrated().await;
    seed(&db).await;
    let op = json!({"fn": "index", "owner": {"ownerUserId": U1, "workspaceId": null},
        "purpose": "note", "sourceId": "ancestors", "content": "# Root\n\nroot\n\n## Middle\n\nmiddle\n\n### Leaf\n\nleaf"});
    assert_eq!(rust_index(&db, &op).await, json!({"stored": 3}));
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM embeddings ORDER BY (metadata->>'chunkIndex')::int",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let personal = KnowledgeScope::Personal {
        user_id: U1.into(),
        workspace_id: None,
    };
    let chain = ancestor_headings(&db, &personal, &ids[2]).await.unwrap();
    assert_eq!(
        chain.iter().map(|h| h.id.clone()).collect::<Vec<_>>(),
        ids[..2]
    );
    sqlx::query("UPDATE embeddings SET user_id = $1::uuid WHERE id = $2::uuid")
        .bind(U2)
        .bind(&ids[1])
        .execute(&db)
        .await
        .unwrap();
    assert!(
        ancestor_headings(&db, &personal, &ids[2])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        ancestor_headings(&db, &personal, &ids[1])
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("UPDATE embeddings SET parent_chunk_id = id WHERE id = $1::uuid")
        .bind(&ids[2])
        .execute(&db)
        .await
        .unwrap();
    let cycle = ancestor_headings(&db, &personal, &ids[2]).await.unwrap();
    assert_eq!(cycle.len(), 31);
    assert!(cycle.iter().all(|h| h.id == ids[2]));
    assert!(
        ancestor_headings(&db, &personal, "not-a-uuid")
            .await
            .is_err()
    );
    assert!(!has_readable_rows(&db, &personal, &[], false).await.unwrap());
    assert!(
        !has_readable_rows(&db, &personal, &["missing-purpose".into()], false)
            .await
            .unwrap()
    );
    assert!(
        has_readable_rows(&db, &personal, &["note".into()], false)
            .await
            .unwrap()
    );
}

/// Direct store validates vectors before SQL; dedup refreshes metadata but
/// preserves original vector/model, with owner identity part of dedup key.
#[tokio::test]
async fn store_rejects_invalid_vectors_and_preserves_dedup_identity() {
    use octipus_rag::{Structural, store};
    let (_pg, db) = migrated().await;
    seed(&db).await;
    let other = owner(&json!({"ownerUserId": U2, "workspaceId": null}));
    let owner = owner(&json!({"ownerUserId": U1, "workspaceId": null}));
    let model = EmbeddingModel {
        model_id: "original".into(),
        ..EmbeddingModel::default()
    };
    let structure = Structural::default();
    let metadata = Map::new();
    for invalid in [
        vec![],
        vec![f64::INFINITY],
        vec![f64::NEG_INFINITY],
        vec![f64::NAN],
    ] {
        assert!(matches!(
            store(
                &db, &owner, "note", "dedup", "body", &invalid, &metadata, &structure, None, &model
            )
            .await,
            Err(octipus_rag::Error::InvalidVector(_))
        ));
    }
    let id = store(
        &db,
        &owner,
        "note",
        "dedup",
        "body",
        &[1.0, 0.0],
        &metadata,
        &structure,
        None,
        &model,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE embeddings SET last_verified_at = '2000-01-01' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&db)
        .await
        .unwrap();
    let updated = json!({"title": "new"}).as_object().unwrap().clone();
    let replacement = EmbeddingModel {
        model_id: "replacement".into(),
        ..EmbeddingModel::default()
    };
    let again = store(
        &db,
        &owner,
        "note",
        "dedup",
        "body",
        &[0.0, 1.0],
        &updated,
        &structure,
        Some(REPO),
        &replacement,
    )
    .await
    .unwrap();
    assert_eq!(again, id);
    let row = sqlx::query("SELECT model, embedding::text AS vector, metadata::text AS metadata, repo_id::text AS repo, last_verified_at > '2000-01-01' AS refreshed FROM embeddings WHERE id = $1::uuid")
        .bind(&id).fetch_one(&db).await.unwrap();
    assert_eq!(row.get::<String, _>("model"), "original");
    assert_eq!(row.get::<String, _>("vector"), "[1,0]");
    assert_eq!(
        serde_json::from_str::<Value>(&row.get::<String, _>("metadata")).unwrap(),
        Value::Object(updated)
    );
    assert_eq!(row.get::<String, _>("repo"), REPO);
    assert!(row.get::<bool, _>("refreshed"));
    let other_id = store(
        &db,
        &other,
        "note",
        "dedup",
        "body",
        &[1.0, 0.0],
        &metadata,
        &structure,
        None,
        &model,
    )
    .await
    .unwrap();
    assert_ne!(other_id, id);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM embeddings")
            .fetch_one(&db)
            .await
            .unwrap(),
        2
    );
}

/// Fixed-corpus timing evidence; correctness assertions avoid timing thresholds
/// so slower shared hosts cannot make this benchmark flaky.
#[test]
fn benchmark_structural_chunking_fixed_corpus() {
    use std::fmt::Write as _;
    let corpus = (0..1000).fold(String::new(), |mut corpus, i| {
        write!(corpus, "# Section {i}\n\nContent for section {i}.\n\n").unwrap();
        corpus
    });
    let start = std::time::Instant::now();
    for _ in 0..10 {
        let chunks = chunk_markdown(std::hint::black_box(&corpus));
        assert_eq!(chunks.len(), 1000);
        assert_eq!(chunks[999].section_path, vec!["Section 999"]);
    }
    eprintln!(
        "chunking benchmark: 10 x {} bytes, 1000 sections: {:?}",
        corpus.len(),
        start.elapsed()
    );
}
