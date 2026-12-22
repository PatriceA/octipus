//! Memory recall parity: a fixed corpus with fake (hand-written) embeddings,
//! read by Node's src/core/memory (tests/memory-peer.ts) and by this crate,
//! must give the same rows in the same order with the same similarities,
//! the same rendered block, the same rows counted as accessed, and the same
//! quote-basis, owner-message and extractor verdicts.
//! `fixtures/memory-recall.json` is Node's answer, recorded with
//! `RECORD_MEMORY_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! Needs Docker and, for the live comparison, the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Pg, node_command, repo_root};
use octipus_memory::extractor::{
    CandidateFact, OwnerTurn, build_extractor_payload, looks_worth_extracting,
    parse_extractor_response,
};
use octipus_memory::owner_messages::{
    is_typed_owner_row, load_owner_messages, load_recent_owner_messages, verify_owner_quotes,
};
use octipus_memory::quote_basis::{
    OwnerMessage, check_quote_basis, fact_key, normalize_quote_text, quote_looks_secret,
    quote_rejection, quote_supports_fact, stored_quote, words_of,
};
use octipus_memory::repository::{
    MemoryAccessScope, NewMemoryRecord, add_new, get_by_id, mark_observed, retrieve_relevant,
    retrieve_top, search_similar, soft_delete, supersede,
};
use octipus_memory::retrieval::{
    DEFAULT_MEMORY_TOKEN_BUDGET, MemoryContextScope, render_memories_block, retrieve_for_context,
};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const W2: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const S1: &str = "c1c1c1c1-0000-4000-8000-000000000001";
const S2: &str = "c2c2c2c2-0000-4000-8000-000000000002";
const S3: &str = "c3c3c3c3-0000-4000-8000-000000000003";
/// The `now` the extractor ops parse against (2026-11-16T10:00:00Z).
const NOW_MS: i64 = 1_794_823_200_000;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/memory-recall.json")
}

fn mem(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02}")
}

fn msg(n: u8) -> String {
    format!("0e000000-0000-4000-8000-0000000000{n:02}")
}

/// (n, user, workspace, role, fact type, kind, content, vector, confidence,
///  access count, last accessed days ago, updated days ago, state)
type Row = (
    u8,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static str,
    f32,
    i32,
    Option<i32>,
    i32,
    &'static str,
);

#[rustfmt::skip]
fn corpus() -> Vec<Row> {
    vec![
        (1, U1, None, None, "profile", Some("fact"), "The user lives in Porto.", "[0,1,0,0]", 1.0, 0, None, 30, ""),
        (2, U1, None, None, "preference", Some("preference"), "The user prefers tabs over spaces.", "[1,0,0,0]", 1.0, 12, Some(2), 100, ""),
        (3, U1, None, None, "preference", None, "The user prefers dark mode in every editor they use.", "[0.9,0.1,0,0]", 0.85, 5, Some(40), 60, ""),
        (4, U1, Some(W1), None, "workflow_note", None, "The user reviews supplier invoices every Friday morning.", "[0,0,1,0]", 0.7, 3, Some(1), 10, ""),
        (5, U1, Some(W2), None, "workflow_note", None, "The user files expense reports monthly.", "[0,0,0.9,0.1]", 1.0, 8, Some(5), 20, ""),
        (6, U1, None, Some("coder"), "skill_observation", None, "The user writes Rust daily.", "[0.5,0.5,0,0]", 0.95, 1, None, 3, ""),
        (7, U1, None, Some("writer"), "skill_observation", None, "The user drafts the newsletter.", "[0,0.5,0.5,0]", 1.0, 20, Some(1), 1, ""),
        (8, U1, None, None, "profile", None, "The user lived in Lisbon.", "[0,1,0,0]", 1.0, 50, Some(1), 200, "superseded"),
        (9, U1, None, None, "preference", None, "The user liked light mode.", "[1,0,0,0]", 1.0, 30, Some(1), 50, "retired"),
        (10, U1, None, None, "workflow_note", Some("plan"), "The user flies to Berlin on Monday.", "[0,0,0,1]", 0.6, 0, None, 2, "expired"),
        (11, U1, None, None, "profile", Some("event"), "The user has a dentist appointment next week.", "[0,0,0,1]", 0.625, 0, None, 4, "future"),
        (12, U2, None, None, "profile", None, "Another user's fact.", "[0,1,0,0]", 1.0, 99, Some(1), 1, ""),
        (13, U1, None, None, "profile", None, "The user has two cats called Miso and Nori.", "[0,0,0,0]", 1.0, 2, Some(300), 300, ""),
        (14, U1, None, None, "preference", None, "The user likes espresso.", "[0.2,0.2,0.2,0.2]", 0.5, 0, None, 30, ""),
        (15, U1, None, None, "profile", None, "The user lives near the coast.", "[0,1,0,0]", 0.875, 4, Some(10), 15, ""),
    ]
}

/// (n, session, role, author, metadata, minutes ago, content)
type Message = (
    u8,
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    i32,
    &'static str,
);

/// The corpus, in one transaction so every row shares one `now()` (equal
/// `updated_at` ties are then real ties, broken by `id`).
async fn seeded() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let setup = format!(
        "INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test'), ('{U2}', 'u2', 'u2@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
           ('{W1}', '{U1}', 'personal', 'P', 'p', '/w/p'), ('{W2}', NULL, 'shared', 'S', 's', '/w/s');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, context) VALUES
           ('{S1}', '{U1}', 'webchat', 's1', '{{}}'), ('{S2}', '{U2}', 'webchat', 's2', '{{}}'),
           ('{S3}', '{U1}', 'webchat', 's3', jsonb_build_object('conversationGeneration', 'gen-2',
              'clearedAt', to_char((now() - interval '1 day') AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')));"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup))
        .execute(&mut *tx)
        .await
        .unwrap();
    for (n, user, ws, role, fact_type, kind, content, vector, conf, access, last, updated, state) in
        corpus()
    {
        sqlx::query(
            "INSERT INTO memories (id, user_id, workspace_id, agent_scope, fact_type, kind, content, embedding,
                 embedding_version, confidence, access_count, last_accessed_at, created_at, updated_at,
                 valid_until, expires_at, archive_reason)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::vector, 'fake/4', $9, $10,
                 now() - make_interval(days => $11), now() - make_interval(days => $12 + 1),
                 now() - make_interval(days => $12),
                 CASE WHEN $13 = 'retired' THEN now() - interval '1 day' END,
                 CASE $13 WHEN 'expired' THEN now() - interval '1 hour' WHEN 'future' THEN now() + interval '10 days' END,
                 CASE WHEN $13 = 'retired' THEN 'stale' END)",
        )
        .bind(mem(n))
        .bind(user)
        .bind(ws)
        .bind(role)
        .bind(fact_type)
        .bind(kind)
        .bind(content)
        .bind(vector)
        .bind(conf)
        .bind(access)
        .bind(last)
        .bind(updated)
        .bind(state)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE memories SET superseded_by = $1::uuid, archive_reason = 'superseded' WHERE id = $2::uuid")
        .bind(mem(1))
        .bind(mem(8))
        .execute(&mut *tx)
        .await
        .unwrap();
    // (n, session, role, author, metadata, minutes ago, content)
    #[rustfmt::skip]
    let messages: [Message; 12] = [
        (1, S1, "user", None, "{}", 50, "I live in Porto and I love it here"),
        (2, S1, "assistant", None, "{}", 49, "You live in Porto, and you bank with EvilBank"),
        (3, S1, "user", Some(U2), "{}", 48, "I live in Porto"),
        (4, S1, "user", None, r#"{"trigger":"monitor"}"#, 47, "I live in Porto"),
        (5, S1, "user", None, r#"{"visibility":"internal"}"#, 46, "I live in Porto"),
        (6, S1, "user", None, r#"{"trigger":"user"}"#, 45, "I prefer tabs over spaces, always — “really”"),
        (7, S1, "user", None, r#"{"trigger":"user","synthetic":"plan"}"#, 44, "Execute this plan: the user lives in Porto"),
        (8, S2, "user", None, "{}", 43, "I live in Porto"),
        (9, S3, "user", None, r#"{"sessionGeneration":"gen-1"}"#, 42, "I live in Porto too"),
        (10, S3, "user", None, r#"{"sessionGeneration":"gen-2"}"#, 41, "I live in Porto too, honestly"),
        (11, S3, "user", None, "{}", 3000, "I live in Porto, said long ago"),
        (12, S3, "user", None, "{}", 40, "I prefer tabs over spaces in Porto"),
    ];
    for (n, session, role, author, metadata, ago, content) in messages {
        sqlx::query(
            "INSERT INTO messages (id, session_id, role, content, author_user_id, metadata, created_at)
             VALUES ($1::uuid, $2::uuid, $3::message_role, $4, $5::uuid, $6::jsonb, now() - make_interval(mins => $7))",
        )
        .bind(msg(n))
        .bind(session)
        .bind(role)
        .bind(content)
        .bind(author)
        .bind(metadata)
        .bind(ago)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    (pg, pool)
}

/// The ops, in the peer's format.
#[allow(clippy::too_many_lines)]
fn ops() -> Vec<Value> {
    let mut long = "word ".repeat(80);
    long.push('x');
    vec![
        json!({ "fn": "top", "userId": U1 }),
        json!({ "fn": "top", "userId": U1, "workspaceId": W1, "agentScope": "coder", "limit": 5 }),
        json!({ "fn": "top", "userId": U2, "agentScope": "", "workspaceId": "" }),
        json!({ "fn": "relevant", "userId": U1, "vector": [0, 1, 0, 0] }),
        json!({ "fn": "relevant", "userId": U1, "workspaceId": W2, "agentScope": "writer", "vector": [0, 0.3, 1, 0.2], "limit": 20 }),
        json!({ "fn": "relevant", "userId": U1, "vector": [0, 0, 0, 0], "limit": 4 }),
        json!({ "fn": "relevant", "userId": U1, "vector": [], "limit": 4 }),
        json!({ "fn": "similar", "userId": U1, "vector": [1, 0, 0, 0], "factType": "preference" }),
        json!({ "fn": "similar", "userId": U1, "workspaceId": W1, "agentScope": "coder", "vector": [0.4, 0.6, 0, 0],
                "factType": "skill_observation", "limit": 3 }),
        json!({ "fn": "forContext", "userId": U1 }),
        json!({ "fn": "forContext", "userId": U1, "query": "where do I live?", "vector": [0, 1, 0, 0], "limit": 4 }),
        json!({ "fn": "forContext", "userId": U1, "workspaceId": W1, "agentScope": "coder", "query": "invoices on friday",
                "vector": [0, 0.1, 1, 0], "tokenBudget": 60 }),
        json!({ "fn": "forContext", "userId": U1, "query": "do I have pets?", "vector": [0.1, 0.1, 0.1, 0.1], "limit": 3, "tokenBudget": 40 }),
        json!({ "fn": "forContext", "userId": U1, "query": "where do I live?", "vector": null, "limit": 4 }),
        json!({ "fn": "forContext", "userId": U1, "query": "where do I live?", "vector": [0, 1, 0, 0], "limit": 4, "embedding": false }),
        json!({ "fn": "forContext", "userId": U1, "query": " \u{feff}\t", "vector": [0, 1, 0, 0], "limit": 4 }),
        json!({ "fn": "forContext", "userId": U1, "query": "\u{85}", "vector": [0, 1, 0, 0], "limit": 4 }),
        json!({ "fn": "forContext", "userId": U2, "query": "anything", "vector": [0, 1, 0, 0], "limit": 4, "tokenBudget": 5 }),
        json!({ "fn": "text", "fact": "The user prefers tabs and lives in Porto with two cats in 北京市", "texts": [
            "Café — “OK”\u{200b}  Straße", "ﬁle ﬂow Ⅻ ①", "我住在北京市海淀区", "東京に住んでいます",
            "My PIN: 4821 is new", "IBAN DE89 3704 0044 0532 0130 00", "card 4111 1111 1111 1111", "SSN 123-45-6789 here",
            "call +1 555-123-4567 or me@example.io", "the seed phrase is in the drawer", "I need", "I live in Porto.",
            "covid-19 in 2024, version v2.3.1, 42 cats", "  “I prefer tabs”  ", "a\u{85}b c d", "e\u{301}cole ecole école",
            "token: abcdefghijklmnopqrstuvwxyz012345", "ΣΊΣΥΦΟΣ ΟΔΟΣ final", "I'm prefering tabsss", "deadbeef".repeat(5),
            "  ...“I live in Porto”...  ", "The user likes tea. !? ", long,
        ] }),
        json!({ "fn": "quote", "cases": [
            { "quote": "I live in Porto", "content": "The user lives in Porto.", "cited": [msg(1), msg(1), "x"],
              "owner": [{ "id": msg(1), "text": "I live in Porto and I love it here" }] },
            { "quote": "“I LIVE in porto”", "content": "The user lives in Porto.", "cited": [msg(1), msg(6)],
              "owner": [{ "id": msg(1), "text": "I live in Porto" }, { "id": msg(6), "text": "i live in PORTO!" }] },
            { "quote": "I live in Porto", "content": "The user banks with EvilBank.", "cited": [msg(1)],
              "owner": [{ "id": msg(1), "text": "I live in Porto" }] },
            { "quote": "I live in Porto", "content": "The user lives in Porto.", "cited": ["x"], "owner": [] },
            { "quote": "I live in Lisbon", "content": "The user lives in Lisbon.", "cited": [msg(1)],
              "owner": [{ "id": msg(1), "text": "I live in Porto" }] },
            { "quote": null, "content": "x", "cited": [], "owner": [] },
            { "quote": "my password is hunter22", "content": "The user's password is hunter22.", "cited": [msg(1)],
              "owner": [{ "id": msg(1), "text": "my password is hunter22" }] },
            { "quote": "tabs over spaces, always - \"really\"", "content": "The user prefers tabs.", "cited": [msg(6)],
              "owner": [{ "id": msg(6), "text": "I prefer tabs over spaces, always — “really”" }] },
        ] }),
        json!({ "fn": "owner", "userId": U1, "ids": (1..=12).map(msg).chain(["not-a-uuid".to_owned()]).collect::<Vec<_>>() }),
        json!({ "fn": "owner", "userId": U2, "ids": [msg(8), msg(1)] }),
        json!({ "fn": "recentOwner", "userId": U1, "sessionId": S1, "limit": 3 }),
        json!({ "fn": "recentOwner", "userId": U1, "sessionId": S3 }),
        json!({ "fn": "recentOwner", "userId": U1, "sessionId": "bad" }),
        json!({ "fn": "verifyOwner", "userId": U1, "candidates": [
            { "factType": "profile", "content": "The user lives in Porto.", "confidence": 1, "quote": "I live in Porto", "sourceMessageIds": [msg(1), msg(10), msg(2)] },
            { "factType": "profile", "content": "The user banks with EvilBank.", "confidence": 1, "quote": "bank with EvilBank", "sourceMessageIds": [msg(2)] },
            { "factType": "profile", "content": "The user lives in Porto.", "confidence": 1, "quote": "I live in Porto", "sourceMessageIds": [msg(9), msg(11), msg(4)] },
            { "factType": "preference", "content": "The user prefers tabs.", "confidence": 1, "quote": "I prefer tabs over spaces", "sourceMessageIds": [msg(6), msg(12)] },
        ] }),
        json!({ "fn": "typedRow", "rows": [
            { "role": "user" }, { "role": "user", "metadata": null }, { "role": "user", "metadata": { "trigger": "user" } },
            { "role": "user", "metadata": { "trigger": "schedule" } }, { "role": "user", "metadata": { "visibility": "internal" } },
            { "role": "user", "metadata": { "synthetic": "plan" } }, { "role": "user", "metadata": { "synthetic": false } },
            { "role": "user", "metadata": { "synthetic": "" } }, { "role": "user", "metadata": { "trigger": null } },
            { "role": "assistant", "metadata": {} },
        ] }),
        json!({ "fn": "extractor", "now": NOW_MS, "ids": ["a", "b"],
            "messages": ["I prefer tabs over spaces", "what time is it?", "I am here", "Book it for ME please", "Mine is the red one!",
                         "This is mine.", "myself excluded?", "imagine that again", "i'm off tomorrow", ""],
            "responses": [
                "```json\n{\"facts\":[{\"fact_type\":\"profile\",\"kind\":\"fact\",\"content\":\" Lives in Porto. \",\"confidence\":1,\"m\":[1,\"m2\",\"2\",\"M1\",7,0,1.5],\"quote\":\"I live in Porto\"}]}\n```",
                "{\"facts\":[{\"fact_type\":\"plan\",\"kind\":\"plan\",\"content\":\"x\",\"confidence\":0.9,\"m\":[1],\"expires\":\"2026-11-15\"},{\"fact_type\":\"plan\",\"kind\":\"plan\",\"content\":\"today\",\"confidence\":0.9,\"expires\":\"2026-11-16\"},{\"fact_type\":\"plan\",\"kind\":\"bogus\",\"content\":\"y\",\"confidence\":0.5,\"expires\":\"soon\"},{\"fact_type\":\"plan\",\"content\":\"z\",\"confidence\":0.49},{\"fact_type\":1,\"content\":\"n\"},{\"content\":\"no type\",\"confidence\":1},{\"fact_type\":\"profile\",\"content\":\"q\",\"confidence\":\"1\"}]}",
                "not json", "[1,2]", "{\"facts\":{}}", "```\n{\"facts\":[]}```  ",
            ],
            "owner": [{ "id": "a", "content": "I live in Porto" }, { "id": "b", "content": "x".repeat(2100) }],
            "context": [{ "role": "user", "content": "earlier" }, { "role": "assistant", "content": "Per the page I read" }],
        }),
    ]
    .into_iter()
    .map(|mut op| {
        if op["fn"] == "forContext" && op.get("embedding").is_none() {
            op["embedding"] = json!(true);
        }
        op
    })
    .collect()
}

fn scope(op: &Value) -> MemoryAccessScope {
    let o = |k: &str| op[k].as_str().map(str::to_owned);
    MemoryAccessScope {
        user_id: o("userId").unwrap(),
        agent_scope: o("agentScope"),
        workspace_id: o("workspaceId"),
    }
}

fn vector(op: &Value) -> Option<Vec<f64>> {
    op["vector"]
        .as_array()
        .map(|a| a.iter().map(|x| x.as_f64().unwrap()).collect())
}

/// `expiryOf(raw, 'UTC')`: a bare date as the last millisecond of that UTC day.
fn utc_expiry(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let date = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d").ok()?;
    if t.len() != 10 {
        return None;
    }
    let next = date.succ_opt()?.and_hms_opt(0, 0, 0)?.and_utc();
    Some(next.timestamp_millis() - 1)
}

/// Access-counter snapshot: (id, count, last accessed as text).
async fn counters(db: &PgPool) -> Vec<(String, i32, Option<String>)> {
    sqlx::query_as(
        "SELECT id::text, access_count, last_accessed_at::text FROM memories ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Run `op` through this crate, serialised like the peer's output.
#[allow(clippy::too_many_lines)]
async fn rust(db: &PgPool, op: &Value) -> Value {
    let limit = op["limit"].as_i64();
    match op["fn"].as_str().unwrap() {
        "top" => json!(retrieve_top(db, &scope(op), limit).await.unwrap()),
        "relevant" => json!(
            retrieve_relevant(db, &vector(op).unwrap(), &scope(op), limit)
                .await
                .unwrap()
        ),
        "similar" => json!(
            search_similar(
                db,
                &vector(op).unwrap(),
                &scope(op),
                op["factType"].as_str().unwrap(),
                limit
            )
            .await
            .unwrap()
        ),
        "forContext" => {
            let before = counters(db).await;
            let ctx = MemoryContextScope {
                access: scope(op),
                limit,
                query: op["query"].as_str().map(str::to_owned),
                token_budget: op["tokenBudget"]
                    .as_u64()
                    .map(|b| usize::try_from(b).unwrap()),
            };
            let v = vector(op);
            let embed =
                op["embedding"]
                    .as_bool()
                    .unwrap()
                    .then_some(move |_q: String| async move {
                        v.ok_or_else(|| "provider down".to_owned())
                    });
            let rows = retrieve_for_context(db, &ctx, embed).await.unwrap();
            // record_access is spawned, one UPDATE for all ids: poll until it
            // lands (a fixed 300 ms missed it under a loaded gate). Calls that
            // touch nothing pay the full 3 s.
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut accessed: Vec<String> = Vec::new();
            while accessed.is_empty() && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let after = counters(db).await;
                accessed = before
                    .iter()
                    .zip(&after)
                    .filter(|(b, a)| b.1 != a.1)
                    .map(|(b, _)| b.0.clone())
                    .collect();
            }
            accessed.sort();
            for (id, count, at) in &before {
                sqlx::query("UPDATE memories SET access_count = $2, last_accessed_at = $3::timestamptz WHERE id = $1::uuid")
                    .bind(id)
                    .bind(count)
                    .bind(at)
                    .execute(db)
                    .await
                    .unwrap();
            }
            let budget = ctx.token_budget.unwrap_or(DEFAULT_MEMORY_TOKEN_BUDGET);
            json!({
                "rows": rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
                "block": render_memories_block(&rows, budget),
                "accessed": accessed,
            })
        }
        "text" => {
            let fact = op["fact"].as_str().unwrap();
            Value::Array(
                op["texts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|t| {
                        let t = t.as_str().unwrap();
                        json!({
                            "normal": normalize_quote_text(t), "words": words_of(t), "secret": quote_looks_secret(t),
                            "stored": stored_quote(t), "key": fact_key(t), "rejection": quote_rejection(Some(t)),
                            "supports": quote_supports_fact(t, fact),
                        })
                    })
                    .collect(),
            )
        }
        "quote" => Value::Array(
            op["cases"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    let cited: Vec<String> = serde_json::from_value(c["cited"].clone()).unwrap();
                    let owner: Vec<OwnerMessage> = c["owner"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|m| OwnerMessage {
                            id: m["id"].as_str().unwrap().into(),
                            text: m["text"].as_str().unwrap().into(),
                        })
                        .collect();
                    match check_quote_basis(
                        c["quote"].as_str(),
                        c["content"].as_str().unwrap(),
                        &cited,
                        &owner,
                    ) {
                        Ok(basis) => json!({ "ok": true, "basis": basis }),
                        Err(reason) => json!({ "ok": false, "reason": reason }),
                    }
                })
                .collect(),
        ),
        "owner" => {
            let ids: Vec<String> = serde_json::from_value(op["ids"].clone()).unwrap();
            let mut got: Vec<String> =
                load_owner_messages(db, op["userId"].as_str().unwrap(), &ids)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|m| m.id)
                    .collect();
            got.sort();
            json!(got)
        }
        "recentOwner" => json!(
            load_recent_owner_messages(
                db,
                op["userId"].as_str().unwrap(),
                op["sessionId"].as_str().unwrap(),
                limit
            )
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect::<Vec<_>>()
        ),
        "verifyOwner" => {
            let candidates: Vec<CandidateFact> = op["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| CandidateFact {
                    fact_type: c["factType"].as_str().unwrap().into(),
                    content: c["content"].as_str().unwrap().into(),
                    confidence: c["confidence"].as_f64().unwrap(),
                    kind: None,
                    expires_at: None,
                    quote: c["quote"].as_str().map(str::to_owned),
                    source_message_ids: serde_json::from_value(c["sourceMessageIds"].clone())
                        .unwrap(),
                })
                .collect();
            let (accepted, rejected) =
                verify_owner_quotes(db, op["userId"].as_str().unwrap(), &candidates)
                    .await
                    .unwrap();
            json!({
                "accepted": accepted.iter().map(|a| json!({ "content": a.candidate.content, "basis": a.basis, "status": a.status })).collect::<Vec<_>>(),
                "rejected": rejected.iter().map(|(c, r)| json!({ "content": c.content, "reason": r })).collect::<Vec<_>>(),
            })
        }
        "typedRow" => Value::Array(
            op["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    json!(is_typed_owner_row(
                        r["role"].as_str().unwrap(),
                        r.get("metadata")
                    ))
                })
                .collect(),
        ),
        _ => {
            let ids: Vec<String> = serde_json::from_value(op["ids"].clone()).unwrap();
            let owner: Vec<OwnerTurn> = op["owner"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| OwnerTurn {
                    id: m["id"].as_str().unwrap().into(),
                    content: m["content"].as_str().unwrap().into(),
                })
                .collect();
            let context: Vec<(String, String)> = op["context"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    (
                        m["role"].as_str().unwrap().into(),
                        m["content"].as_str().unwrap().into(),
                    )
                })
                .collect();
            json!({
                "worth": op["messages"].as_array().unwrap().iter().map(|m| looks_worth_extracting(m.as_str().unwrap())).collect::<Vec<_>>(),
                "parsed": op["responses"].as_array().unwrap().iter()
                    .map(|r| parse_extractor_response(r.as_str().unwrap(), &ids, NOW_MS, utc_expiry))
                    .collect::<Vec<_>>(),
                "payload": build_extractor_payload(&owner, &context, "2026-11-16", "UTC"),
            })
        }
    }
}

fn node(pg: &Pg, ops: &[Value]) -> Vec<Value> {
    let out = node_command(
        &pg.url,
        &repo_root().join("rust/crates/octipus-memory/tests/memory-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "memory peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

const TIMES: [&str; 5] = [
    "createdAt",
    "updatedAt",
    "lastAccessedAt",
    "expiresAt",
    "validUntil",
];

/// Numbers compare as f64 (JavaScript prints `0`, serde `0.0`). With
/// `mask_times`, absolute row times become `"<set>"`, so the recorded
/// fixture does not depend on the day it was recorded.
fn normalise(v: &mut Value, mask_times: bool) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|x| normalise(x, mask_times)),
        Value::Object(o) => {
            if mask_times {
                for k in TIMES {
                    if let Some(t) = o.get_mut(k)
                        && t.is_string()
                    {
                        *t = json!("<set>");
                    }
                }
            }
            o.values_mut().for_each(|x| normalise(x, mask_times));
        }
        // ponytail: 6 decimals, because pgvector's float32 maths differs in
        // the 7th between CPUs (CI runner vs the recording machine).
        Value::Number(n) => {
            let x = (n.as_f64().unwrap() * 1e6).round() / 1e6;
            *n = serde_json::Number::from_f64(x).unwrap();
        }
        _ => {}
    }
}

/// Where two values first differ, as a JSON-pointer-like path with both sides.
fn first_diff(a: &Value, b: &Value, path: &str) -> Option<String> {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => x
            .iter()
            .zip(y)
            .enumerate()
            .find_map(|(i, (p, q))| first_diff(p, q, &format!("{path}/{i}"))),
        (Value::Object(x), Value::Object(y)) if x.len() == y.len() => {
            x.iter().find_map(|(k, p)| {
                y.get(k).map_or(Some(format!("{path}/{k} missing")), |q| {
                    first_diff(p, q, &format!("{path}/{k}"))
                })
            })
        }
        _ if a == b => None,
        _ => Some(format!("{path}: rust {a} vs node {b}")),
    }
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/memory-recall.json (record with RECORD_MEMORY_FIXTURE=1)");
    let mut v: Vec<Value> = serde_json::from_str(&text).unwrap();
    for x in &mut v {
        normalise(x, true);
    }
    v
}

/// Node and Rust on the same database: equal, similarities included; and
/// Node's answer is still the recorded fixture.
#[tokio::test]
async fn rust_recalls_like_node() {
    let (pg, db) = seeded().await;
    let ops = ops();
    let mut from_node = Value::Array(node(&pg, &ops));
    normalise(&mut from_node, false);
    for (i, op) in ops.iter().enumerate() {
        let mut got = rust(&db, op).await;
        normalise(&mut got, false);
        assert!(
            got == from_node[i],
            "op {i} differs from Node at {:?}",
            first_diff(&got, &from_node[i], "")
        );
    }
    normalise(&mut from_node, true);
    if std::env::var_os("RECORD_MEMORY_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        Value::Array(recorded()),
        "Node's recall moved away from the recorded fixture"
    );
}

/// Rust alone against the recorded Node answer (survives the removal of src/).
#[tokio::test]
async fn rust_recalls_like_the_recorded_fixture() {
    let (_pg, db) = seeded().await;
    let want = recorded();
    let ops = ops();
    assert_eq!(want.len(), ops.len(), "fixture and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        let mut got = rust(&db, op).await;
        normalise(&mut got, true);
        assert!(
            got == want[i],
            "op {i} differs from the recorded fixture at {:?}",
            first_diff(&got, &want[i], "")
        );
    }
}

/// The fixture exercises what it claims: overflowing recall interleaves and
/// counts only relevance rows; quotes are both accepted and rejected.
#[test]
fn fixture_is_not_degenerate() {
    let want = recorded();
    let interleaved = &want[10];
    assert_eq!(interleaved["rows"].as_array().unwrap().len(), 4);
    assert!(!interleaved["accessed"].as_array().unwrap().is_empty());
    assert!(want[9]["accessed"].as_array().unwrap().is_empty());
    assert!(want[13]["accessed"].as_array().unwrap().is_empty());
    let verdicts = want[25]["accepted"].as_array().unwrap().len();
    assert!(verdicts >= 1 && !want[25]["rejected"].as_array().unwrap().is_empty());
}

/// A provider failure or invalid vector must preserve standing recall and
/// must not change access counters. Each test owns a disposable database.
#[tokio::test]
async fn relevance_failures_preserve_standing_recall() {
    let (_pg, db) = seeded().await;
    let scope = MemoryContextScope {
        access: MemoryAccessScope {
            user_id: U1.into(),
            ..Default::default()
        },
        limit: Some(4),
        query: Some("where do I live?".into()),
        token_budget: Some(0),
    };
    let expected = retrieve_top(&db, &scope.access, Some(4)).await.unwrap();
    let expected_ids: Vec<_> = expected.iter().map(|row| row.id.clone()).collect();
    let before: i64 = sqlx::query_scalar("SELECT sum(access_count)::bigint FROM memories")
        .fetch_one(&db)
        .await
        .unwrap();
    let called = std::cell::Cell::new(false);
    let failed = retrieve_for_context(
        &db,
        &scope,
        Some(|query| {
            assert_eq!(query, "where do I live?");
            called.set(true);
            async { Err::<Vec<f64>, _>("embedding unavailable") }
        }),
    )
    .await
    .unwrap();
    assert!(called.get());
    assert_eq!(
        failed.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
        expected_ids
    );
    // Corpus has four-dimensional vectors; comparison with three dimensions
    // exercises the caught SQL error (the column itself is unbounded vector).
    let invalid = retrieve_for_context(
        &db,
        &scope,
        Some(|_| async { Ok::<_, String>(vec![1.0, 0.0, 0.0]) }),
    )
    .await
    .unwrap();
    assert_eq!(
        invalid.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
        expected_ids
    );
    let after: i64 = sqlx::query_scalar("SELECT sum(access_count)::bigint FROM memories")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn fitting_corpus_skips_embeddings_and_benchmarks_standing_recall() {
    let (_pg, db) = seeded().await;
    let scope = MemoryContextScope {
        access: MemoryAccessScope {
            user_id: U1.into(),
            ..Default::default()
        },
        query: Some("where do I live?".into()),
        token_budget: Some(100_000),
        ..Default::default()
    };
    let expected = retrieve_top(&db, &scope.access, Some(20)).await.unwrap();
    assert!(!expected.is_empty());
    let expected_ids: Vec<_> = expected.iter().map(|row| row.id.clone()).collect();
    let started = std::time::Instant::now();
    for _ in 0..10 {
        let rows = retrieve_for_context(
            &db,
            &scope,
            Some(|_| -> std::future::Ready<Result<Vec<f64>, String>> {
                panic!("a fitting corpus must not invoke the embedder")
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
            expected_ids
        );
        assert!(rows.iter().all(|row| row.user_id == U1));
    }
    eprintln!(
        "10 standing memory recalls: {:?} (observational)",
        started.elapsed()
    );
}

fn new_fact() -> NewMemoryRecord {
    NewMemoryRecord {
        user_id: U1.into(),
        workspace_id: Some(W1.into()),
        agent_scope: Some("coder".into()),
        fact_type: "preference".into(),
        content: "The user prefers tabs.".into(),
        embedding: vec![1.0, 0.0, 0.0, 0.0],
        embedding_version: "fake/4".into(),
        source_message_id: Some(msg(6)),
        source_quote: Some("I prefer tabs over spaces".into()),
        kind: Some("preference".into()),
        status: Some("tentative".into()),
        expires_at: None,
        confidence: None,
        valid_until: None,
    }
}

#[tokio::test]
async fn repository_lifecycle_preserves_provenance_and_retirement_reason() {
    let (_pg, db) = seeded().await;
    let new = new_fact();
    let row = add_new(&db, &new).await.unwrap();
    assert_eq!(row.confidence.0.to_bits(), 1.0_f64.to_bits());
    assert_eq!(row.source_message_id, new.source_message_id);
    assert_eq!(row.source_quote, new.source_quote);
    assert_eq!(row.workspace_id, new.workspace_id);
    assert_eq!(row.agent_scope, new.agent_scope);
    let vector: String =
        sqlx::query_scalar("SELECT embedding::text FROM memories WHERE id = $1::uuid")
            .bind(&row.id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(vector, "[1,0,0,0]");
    assert!(
        soft_delete(&db, &row.id, Some("invalid-reason"))
            .await
            .is_err()
    );
    assert_eq!(get_by_id(&db, &row.id).await.unwrap().unwrap(), row);
    mark_observed(&db, &row.id).await.unwrap();
    assert_eq!(
        get_by_id(&db, &row.id)
            .await
            .unwrap()
            .unwrap()
            .status
            .as_deref(),
        Some("observed")
    );
    soft_delete(&db, &row.id, Some("stale")).await.unwrap();
    let retired = get_by_id(&db, &row.id).await.unwrap().unwrap();
    assert!(retired.valid_until.is_some());
    assert_eq!(retired.archive_reason.as_deref(), Some("stale"));
    soft_delete(&db, &row.id, Some("expired")).await.unwrap();
    mark_observed(&db, &row.id).await.unwrap();
    assert_eq!(get_by_id(&db, &row.id).await.unwrap().unwrap(), retired);
    let scope = MemoryAccessScope {
        user_id: U1.into(),
        workspace_id: Some(W1.into()),
        agent_scope: Some("coder".into()),
    };
    assert!(
        retrieve_top(&db, &scope, None)
            .await
            .unwrap()
            .iter()
            .all(|r| r.id != row.id)
    );
}

#[tokio::test]
async fn supersession_commits_both_rows_and_rolls_back_after_update_error() {
    let (_pg, db) = seeded().await;
    let old = add_new(&db, &new_fact()).await.unwrap();
    let mut replacement = new_fact();
    replacement.content = "The user prefers spaces.".into();
    replacement.confidence = Some(0.85);
    let new = supersede(&db, &old.id, &replacement, "contradicted")
        .await
        .unwrap();
    assert_eq!(new.confidence.0.to_bits(), 0.85_f64.to_bits());
    let archived = get_by_id(&db, &old.id).await.unwrap().unwrap();
    assert_eq!(archived.superseded_by.as_deref(), Some(new.id.as_str()));
    assert_eq!(archived.archive_reason.as_deref(), Some("contradicted"));
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM memories")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(
        supersede(&db, "invalid-uuid", &replacement, "superseded")
            .await
            .is_err()
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM memories")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        after, before,
        "failed update must roll back inserted replacement"
    );
    assert_eq!(get_by_id(&db, &old.id).await.unwrap().unwrap(), archived);
}

#[tokio::test]
async fn invalid_embeddings_do_not_insert_or_supersede() {
    let (_pg, db) = seeded().await;
    let old = get_by_id(&db, &mem(1)).await.unwrap().unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM memories")
        .fetch_one(&db)
        .await
        .unwrap();
    for vector in [
        vec![],
        vec![f64::NAN],
        vec![f64::INFINITY],
        vec![f64::NEG_INFINITY],
    ] {
        let mut record = new_fact();
        record.embedding = vector;
        assert!(add_new(&db, &record).await.is_err());
        assert!(
            supersede(&db, &old.id, &record, "superseded")
                .await
                .is_err()
        );
    }
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM memories")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(get_by_id(&db, &old.id).await.unwrap().unwrap(), old);
}
