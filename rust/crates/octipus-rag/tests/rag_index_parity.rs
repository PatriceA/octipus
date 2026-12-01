//! Indexing parity: the chunkers cut fixture and generated documents where
//! Node cuts them, and `index_text` (with abstracts), `ancestor_headings`
//! and `has_readable_rows` leave and read the same rows as Node's
//! `EmbeddingService` (tests/rag-index-peer.ts). `fixtures/rag-chunks.json`
//! is Node's chunking of the fixture documents, recorded with
//! `RECORD_RAG_CHUNKS=1`; it keeps the boundary check alive once src/ is gone.
//! Needs Docker and, for the live comparison, the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;

use common::{Pg, node_command, repo_root};
use octipus_rag::{
    EmbeddingModel, IndexRequest, KnowledgeOwner, KnowledgeScope, ancestor_headings,
    chunk_markdown, chunk_text, generate_abstracts, has_readable_rows, index_text, is_code_file,
    looks_like_markdown,
};
use serde_json::{Map, Value, json};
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

fn chunk_ops(docs: &[(String, Option<&str>)]) -> Vec<Value> {
    docs.iter()
        .map(|(content, path)| match path {
            Some(p) => json!({ "fn": "chunks", "content": content, "filePath": p }),
            None => json!({ "fn": "chunks", "content": content }),
        })
        .collect()
}

/// The crate's answer to a `chunks` op, in the peer's shape.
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

fn node(pg: &Pg, ops: &[Value]) -> Vec<Value> {
    let mut child = node_command(
        &pg.url,
        &repo_root().join("rust/crates/octipus-rag/tests/rag-index-peer.ts"),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(Value::Array(ops.to_vec()).to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "rag index peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations = octipus_db::read_migrations(&repo_root().join("src/db/migrations")).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, pool)
}

/// The fixture documents chunk the same in Node and the crate, and Node's
/// answer is still the recorded fixture; the generated ones chunk the same.
#[tokio::test]
async fn chunk_boundaries_match_node() {
    let (pg, _db) = migrated().await;
    let docs = documents();
    let from_node = Value::Array(node(&pg, &chunk_ops(&docs)));
    for (i, (content, path)) in docs.iter().enumerate() {
        assert_eq!(
            rust_chunks(content, *path),
            from_node[i],
            "document {i} differs from Node"
        );
    }
    if std::env::var_os("RECORD_RAG_CHUNKS").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node's chunking moved away from the fixture"
    );

    let generated: Vec<(String, Option<&str>)> =
        generated().into_iter().map(|d| (d, None)).collect();
    let from_node = node(&pg, &chunk_ops(&generated));
    for (i, (content, _)) in generated.iter().enumerate() {
        assert_eq!(
            rust_chunks(content, None),
            from_node[i],
            "generated document {i} differs from Node: {content:?}"
        );
    }
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/rag-chunks.json (record with RECORD_RAG_CHUNKS=1)");
    serde_json::from_str(&text).unwrap()
}

/// The crate alone against Node's recorded chunking (survives phase 6), and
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

/// The peer's `background` model (`generate_abstracts` hands it an owned text).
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

/// Node and the crate index the same documents into equal rows (content,
/// owner, metadata, structure links, versions, vectors, abstracts) and
/// answer the same; `ancestor_headings` and `has_readable_rows` read Node's
/// rows the same way.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario: Node writes, both read, the crate writes
async fn index_rows_match_node() {
    let (pg, db) = migrated().await;
    seed(&db).await;
    let ops = index_ops();
    let from_node = node(&pg, &ops);
    let node_rows = snapshot(&db).await;

    // Reads over Node's rows.
    let deepest: String = sqlx::query_scalar(
        "SELECT id::text FROM embeddings WHERE source_id = '/docs/guide.md' AND section_path = '{Guide,Usage,Flags}'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let overflow: String = sqlx::query_scalar(
        "SELECT id::text FROM embeddings WHERE source_id = '/docs/guide.md' AND heading_level = 0 AND parent_chunk_id IS NOT NULL LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let flat_id: String = sqlx::query_scalar(
        "SELECT id::text FROM embeddings WHERE source_id = 'docs/flat.txt' LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let u1 = json!({ "kind": "personal", "userId": U1, "workspaceId": W_PERSONAL });
    let u1_user = json!({ "kind": "personal", "userId": U1, "workspaceId": null });
    let u2 = json!({ "kind": "personal", "userId": U2, "workspaceId": null });
    let install = json!({ "kind": "install" });
    let space = json!({ "kind": "space", "workspaceId": W_SPACE });
    let mut reads = Vec::new();
    for knowledge in [&u1, &u2, &install, &space] {
        for chunk in [
            &deepest,
            &overflow,
            &flat_id,
            &"99999999-9999-4999-8999-999999999999".to_owned(),
        ] {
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
    let node_reads = node(&pg, &reads);
    for (i, op) in reads.iter().enumerate() {
        let got = if op["fn"] == "ancestors" {
            serde_json::to_value(
                ancestor_headings(
                    &db,
                    &scope(&op["knowledge"]),
                    op["chunkId"].as_str().unwrap(),
                )
                .await
                .unwrap(),
            )
            .unwrap()
        } else {
            let purposes: Vec<String> = serde_json::from_value(op["purposes"].clone()).unwrap();
            json!(
                has_readable_rows(
                    &db,
                    &scope(&op["knowledge"]),
                    &purposes,
                    op["excludeProductDocs"].as_bool().unwrap()
                )
                .await
                .unwrap()
            )
        };
        assert_eq!(got, node_reads[i], "read {i} differs from Node: {op}");
    }
    // Flags skips the body-less Usage up to Guide; the overflow piece sits under Install under Guide.
    assert_eq!(
        node_reads[0].as_array().unwrap().len(),
        1,
        "{}",
        node_reads[0]
    );
    assert_eq!(
        node_reads[1].as_array().unwrap().len(),
        2,
        "{}",
        node_reads[1]
    );

    sqlx::query("DELETE FROM embeddings")
        .execute(&db)
        .await
        .unwrap();
    let mut from_rust = Vec::new();
    for op in &ops {
        from_rust.push(rust_index(&db, op).await);
    }
    assert_eq!(
        Value::Array(from_rust),
        Value::Array(from_node.clone()),
        "index results differ"
    );
    let rust_rows = snapshot(&db).await;
    for (i, (r, n)) in rust_rows
        .as_array()
        .unwrap()
        .iter()
        .zip(node_rows.as_array().unwrap())
        .enumerate()
    {
        assert_eq!(r, n, "row {i} differs from Node");
    }
    assert_eq!(rust_rows, node_rows);
    let rows = node_rows.as_array().unwrap();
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
        from_node[6]["error"].as_str().unwrap().split('"').nth(1),
        Some("src/main.rs")
    );
}

/// Flat indexing with a failed first chunk: Node pairs the stored ids with
/// the first texts (`chunks.slice(0, storedIds.length)`), so chunk 1 gets
/// chunk 0's abstract. The crate pairs each id with its own text (a
/// recorded deviation); every other column equals Node's.
#[tokio::test]
async fn flat_partial_failure_matches_node_except_abstract_pairing() {
    let (pg, db) = migrated().await;
    seed(&db).await;
    let op = flat_partial_op();
    let from_node = node(&pg, std::slice::from_ref(&op));
    let mut node_rows = snapshot(&db).await;
    sqlx::query("DELETE FROM embeddings")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(rust_index(&db, &op).await, from_node[0]);
    let mut rust_rows = snapshot(&db).await;
    let take_abstracts = |rows: &mut Value| -> Vec<Value> {
        rows.as_array_mut()
            .unwrap()
            .iter_mut()
            .map(|r| r.as_object_mut().unwrap().remove("abstract").unwrap())
            .collect()
    };
    let node_abstracts = take_abstracts(&mut node_rows);
    let rust_abstracts = take_abstracts(&mut rust_rows);
    assert_eq!(rust_rows, node_rows);
    // The crate: the summary of each chunk's own text. Node: of the previous chunk's.
    let summary_of = |text: &str| {
        let units: Vec<u16> = format!("S{}:{text}{text}", text.encode_utf16().count())
            .encode_utf16()
            .take(500)
            .collect();
        Value::String(String::from_utf16(&units).unwrap())
    };
    assert!(rust_rows.as_array().unwrap().len() >= 2);
    for (i, row) in rust_rows.as_array().unwrap().iter().enumerate() {
        let own = row["content"].as_str().unwrap();
        assert_eq!(rust_abstracts[i], summary_of(own), "row {i}");
        assert_ne!(
            node_abstracts[i],
            summary_of(own),
            "row {i}: Node pairing changed, revisit the deviation"
        );
    }
}
