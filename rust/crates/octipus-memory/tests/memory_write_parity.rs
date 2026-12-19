//! Memory write parity: the judge (`judgeAndApply`), the repair sweep
//! (`repairMemories`) and the extractor end to end (`extractFacts`), run by
//! Node's src/core/memory (tests/memory-write-peer.ts) and by this crate on
//! two identically seeded databases, with the same fake embeddings, fake
//! decision model and scripted completions. Each op's result and model calls
//! must be equal, and so must every `memories` row afterwards (new row ids
//! named by their content, times as offsets from the seed's anchor).
//! `fixtures/memory-write.json` is Node's answer, recorded with
//! `RECORD_MEMORY_WRITE_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! Needs Docker and, for the live comparison, the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::{HashMap, VecDeque};
use std::future::{Future, ready};
use std::path::PathBuf;
use std::sync::Mutex;

use common::{Pg, node_command, repo_root};
use octipus_memory::background::BackgroundCall;
use octipus_memory::extractor::{
    CandidateFact, ExtractorInput, MEMORY_KINDS, OwnerTurn, extract_facts_from_owner,
};
use octipus_memory::judge::{JudgeContext, JudgeModels, VerifiedFact, judge_and_apply};
use octipus_memory::quote_basis::{QuoteBasis, Verified};
use octipus_memory::repair::repair_memories;
use octipus_memory::repository::ScoredMemory;
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const U3: &str = "33333333-3333-4333-8333-333333333333";
const W1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const PREAMBLE: &str = "<<SECURITY_PREAMBLE>>";
const DAY: i64 = 86_400_000;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/memory-write.json")
}

fn mem(n: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{n:02}")
}

fn msg(n: u8) -> String {
    format!("0e000000-0000-4000-8000-0000000000{n:02}")
}

/// (n, user, workspace, fact type, kind, content, vector, status, source
///  message, quote, access count, created offset, expires offset, retired)
type Row = (
    u8,
    &'static str,
    Option<&'static str>,
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<u8>,
    Option<&'static str>,
    i32,
    i64,
    Option<i64>,
    bool,
);

#[rustfmt::skip]
fn corpus() -> Vec<Row> {
    vec![
        // The judge's corpus (U1).
        (1, U1, None, "preference", None, "The user prefers tabs over spaces.", "[1,0,0,0]", Some("tentative"), Some(1), Some("I prefer tabs"), 0, -30 * DAY, None, false),
        (2, U1, None, "profile", Some("fact"), "The user lives in Porto.", "[0,1,0,0]", Some("observed"), Some(2), None, 3, -20 * DAY, None, false),
        (3, U1, None, "workflow_note", None, "The user reviews invoices on Fridays.", "[0,0,1,0]", Some("tentative"), Some(3), None, 0, -10 * DAY, None, false),
        (4, U1, None, "skill_observation", None, "The user writes Rust.", "[0,0,0,1]", Some("tentative"), Some(4), None, 0, -5 * DAY, None, false),
        // The repair sweep's corpus (U3).
        (11, U3, None, "preference", None, "The user likes tea.", "[1,0,0,0]", Some("tentative"), Some(5), None, 2, -10 * DAY, None, false),
        (12, U3, None, "preference", None, "the user likes TEA!", "[1,0,0,0]", Some("tentative"), Some(6), Some("I like tea"), 2, -5 * DAY, None, false),
        (13, U3, None, "preference", None, "The user likes tea", "[1,0,0,0]", None, Some(5), Some("I really like tea"), 0, -DAY, None, false),
        (14, U3, None, "preference", None, "The user likes tea.", "[1,0,0,0]", None, None, None, 1, -4 * DAY, Some(3 * DAY), false),
        (15, U3, None, "preference", None, "The user likes tea", "[1,0,0,0]", None, None, None, 5, -3 * DAY, Some(3 * DAY), false),
        (16, U3, None, "workflow_note", Some("plan"), "The user flies to Rome.", "[0,0,1,0]", None, None, None, 0, -2 * DAY, Some(-3_600_000), false),
        (17, U3, None, "workflow_note", Some("plan"), "The user flies to Rome.", "[0,0,1,0]", None, None, None, 0, -2 * DAY, Some(-3_600_000), true),
        (18, U3, Some(W1), "preference", None, "The user likes tea.", "[1,0,0,0]", None, None, None, 0, -2 * DAY, None, false),
    ]
}

/// The epoch ms of `t0 + off` as SQL.
const AT: &str = "(timestamptz 'epoch' + ($1::bigint + $2::bigint) * interval '1 millisecond')";

async fn seeded(t0: i64) -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let setup = format!(
        r#"INSERT INTO users (id, username, email, preferences) VALUES
             ('{U1}', 'u1', 'u1@example.test', '{{"timezone":"Europe/Berlin"}}'),
             ('{U2}', 'u2', 'u2@example.test', '{{"timezone":"Mars/Base"}}'),
             ('{U3}', 'u3', 'u3@example.test', '{{}}');
           INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
             ('{W1}', '{U1}', 'personal', 'P', 'p', '/w/p');
           INSERT INTO model_config (name, provider, model_id, topic_roles, metadata, context_window) VALUES
             ('bg-model', 'openai', 'fake-bg', '{{"background":"primary"}}', '{{}}', 128000),
             ('embed-model', 'openai', 'fake-embed', '{{"embedding":"primary"}}',
              '{{"embedPrefixes":{{"document":"passage: ","query":"query: "}}}}', 8192),
             ('decide-model', 'fakedecide', 'fake-decide', '{{"decision":"primary"}}',
              '{{"dataPolicy":{{"hosting":"local","retention":"none","trainsOnInput":false}}}}', 100000);"#
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(setup))
        .execute(&pool)
        .await
        .unwrap();
    for (
        n,
        user,
        ws,
        fact_type,
        kind,
        content,
        vector,
        status,
        source,
        quote,
        access,
        created,
        expires,
        retired,
    ) in corpus()
    {
        let sql = format!(
            "INSERT INTO memories (id, user_id, workspace_id, fact_type, kind, content, embedding, embedding_version,
                 status, source_message_id, source_quote, access_count, created_at, updated_at, expires_at,
                 valid_until, archive_reason)
             VALUES ($3::uuid, $4::uuid, $5::uuid, $6, $7, $8, $9::vector, 'fake/4', $10, $11::uuid, $12, $13,
                 {AT}, {AT},
                 CASE WHEN $14::bigint IS NOT NULL THEN (timestamptz 'epoch' + ($1::bigint + $14::bigint) * interval '1 millisecond') END,
                 CASE WHEN $15 THEN (timestamptz 'epoch' + ($1::bigint - 7200000) * interval '1 millisecond') END,
                 CASE WHEN $15 THEN 'stale' END)"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(t0)
            .bind(created)
            .bind(mem(n))
            .bind(user)
            .bind(ws)
            .bind(fact_type)
            .bind(kind)
            .bind(content)
            .bind(vector)
            .bind(status)
            .bind(source.map(msg))
            .bind(quote)
            .bind(access)
            .bind(expires)
            .bind(retired)
            .execute(&pool)
            .await
            .unwrap();
    }
    (pg, pool)
}

fn cand(fact_type: &str, content: &str, confidence: f64, quote: &str, sources: &[u8]) -> Value {
    json!({
        "factType": fact_type, "content": content, "confidence": confidence,
        "basis": { "quote": quote, "sourceMessageIds": sources.iter().map(|n| msg(*n)).collect::<Vec<_>>() },
        "status": if sources.len() > 1 { "observed" } else { "tentative" },
    })
}

/// The ops, in the peer's format. `t0` dates the PII candidate's expiry.
#[allow(clippy::too_many_lines)]
fn ops(t0: i64) -> Vec<Value> {
    let mut pii = cand(
        "profile",
        "The user's email is alice@example.com",
        0.9,
        "my email is alice@example.com",
        &[8, 9],
    );
    pii["kind"] = json!("possession");
    pii["expiresAt"] = json!(t0 + 10 * DAY);
    let mut stated = cand(
        "relationship",
        "The user reports to Dana.",
        1.0,
        "I report to Dana",
        &[10],
    );
    stated["status"] = json!("stated");
    let owner = |pairs: &[(&str, &str)]| -> Value {
        pairs
            .iter()
            .map(|(id, content)| json!({ "id": id, "content": content }))
            .collect()
    };
    let facts = |list: Value| json!({ "facts": list }).to_string();
    vec![
        json!({
            "fn": "judge",
            "ctx": { "userId": U1, "workspaceId": W1, "agentScope": null, "failOnError": false },
            "candidates": [
                stated,
                cand("profile", "The user owns a red bicycle.", 1.0, "I own a red bicycle", &[11]),
                cand("preference", "the user prefers  TABS over spaces.", 1.0, "I prefer tabs", &[4]),
                cand("profile", "The user lives in Lisbon now.", 0.95, "I live in Lisbon now", &[12]),
                cand("workflow_note", "The user no longer reviews invoices.", 0.8, "I no longer review invoices", &[13]),
                cand("skill_observation", "The user writes Rust every day.", 1.0, "I write Rust every day", &[4]),
                cand("preference", "The user enjoys espresso a lot.", 0.6, "I enjoy espresso a lot", &[14]),
                pii,
                cand("preference", "The user hates semicolons.", 1.0, "I hate semicolons", &[15]),
                cand("skill_observation", "The user writes Rust at work.", 1.0, "I write Rust at work", &[16]),
            ],
            "embeddings": {
                "The user reports to Dana.": [0, 0, 0, 1],
                "The user owns a red bicycle.": [0, 0, 0, 1],
                "the user prefers  TABS over spaces.": [1, 0, 0, 0],
                "The user lives in Lisbon now.": [0, 0.9, 0.1, 0],
                "The user no longer reviews invoices.": [0, 0, 1, 0.05],
                "The user writes Rust every day.": [0, 0, 0.1, 1],
                "The user enjoys espresso a lot.": [0.95, 0.05, 0, 0],
                "The user's email is [EMAIL]": [0, 0, -1, 0],
                "The user writes Rust at work.": [0, 0, 0, 1],
            },
            "decisions": {
                "The user lives in Lisbon now.": { "choice": "UPDATE", "confidence": 0.95 },
                "The user no longer reviews invoices.": { "choice": "DELETE", "confidence": 0.5 },
            },
            "replies": ["{\"action\":\"delete\"}", "```json\n{\"action\":\"NOOP\"}\n```", "not json", null],
        }),
        json!({
            "fn": "judge",
            "ctx": { "userId": U1, "workspaceId": null, "agentScope": null, "failOnError": true },
            "candidates": [cand("preference", "The user prefers light themes.", 1.0, "I prefer light themes", &[17])],
            "embeddings": { "The user prefers light themes.": [0.9, 0.1, 0, 0] },
            "replies": ["garbage"],
        }),
        json!({
            "fn": "judge",
            "ctx": { "userId": U1, "workspaceId": null, "agentScope": "coder", "failOnError": true },
            "candidates": [cand("preference", "The user likes dark roast.", 1.0, "I like dark roast", &[18])],
        }),
        json!({ "fn": "repair", "now": t0 }),
        // Berlin from the profile; Today is the 29th locally (23:30 UTC on the
        // 28th) and the 29th is the spring-forward day.
        json!({
            "fn": "extract", "userId": U1, "now": 1_774_740_600_000_i64,
            "owner": owner(&[("o1", "I fly to Rome tomorrow and I love it"), ("o2", "what time is it")]),
            "context": [{ "role": "assistant", "content": "Earlier reply" }],
            "reply": format!("```json\n{}\n```", facts(json!([
                { "fact_type": "workflow_note", "kind": "plan", "content": " The user flies to Rome on 29 March. ", "confidence": 0.9, "m": [1, "m2", "m9"], "quote": "I fly to Rome tomorrow", "expires": "2026-03-29" },
                { "fact_type": "workflow_note", "kind": "event", "content": "Ended already.", "confidence": 0.9, "m": [1], "expires": "2026-03-28" },
                { "fact_type": "preference", "kind": "nonsense", "content": "Loves Rome.", "confidence": 1, "m": ["1"], "expires": "next week" },
                { "fact_type": "preference", "content": "Weak.", "confidence": 0.4, "m": [1] },
            ]))),
        }),
        // New York given; the 1st is the fall-back day.
        json!({
            "fn": "extract", "userId": U3, "timezone": "America/New_York", "now": 1_793_502_000_000_i64,
            "owner": owner(&[("o1", "My dentist appointment is tomorrow, I'll go")]),
            "reply": facts(json!([
                { "fact_type": "profile", "kind": "event", "content": "Dentist on the 1st.", "confidence": 1, "m": [1], "expires": "2026-11-01" },
                { "fact_type": "profile", "kind": "event", "content": "Today ends at local midnight.", "confidence": 1, "m": [1], "expires": "2026-10-31" },
                { "fact_type": "profile", "kind": "event", "content": "Overflowing date.", "confidence": 1, "m": [1], "expires": " 2026-02-30 " },
            ])),
        }),
        // An invalid saved zone reads as UTC.
        json!({
            "fn": "extract", "userId": U2, "now": 1_781_524_800_000_i64,
            "owner": owner(&[("o1", "I am off to the lake today with my kids")]),
            "reply": facts(json!([{ "fact_type": "relationship", "content": "Has kids.", "confidence": 0.75, "m": [1], "expires": "2026-06-15" }])),
        }),
        // An invalid given zone: printed as given, dates as UTC.
        json!({
            "fn": "extract", "userId": U3, "timezone": "Mars/Base", "now": 1_781_524_800_000_i64,
            "owner": owner(&[("o1", "I leave for my trip on 2026-06-16, myself")]),
            "reply": facts(json!([{ "fact_type": "workflow_note", "kind": "plan", "content": "Trip.", "confidence": 1, "m": [1], "expires": "2026-06-16" }])),
        }),
        // Lord Howe moves by 30 minutes on 4 October.
        json!({
            "fn": "extract", "userId": U1, "timezone": "Australia/Lord_Howe", "now": 1_791_032_400_000_i64,
            "owner": owner(&[("o1", "My regatta is tomorrow and I'm racing")]),
            "reply": facts(json!([{ "fact_type": "workflow_note", "kind": "event", "content": "Regatta.", "confidence": 1, "m": [1], "expires": "2026-10-04" }])),
        }),
        json!({
            "fn": "extract", "userId": U1, "now": 1_781_524_800_000_i64,
            "owner": owner(&[("o1", "what time is it now?")]), "reply": facts(json!([])),
        }),
        json!({
            "fn": "extract", "userId": U1, "timezone": "Asia/Kolkata", "now": 1_781_524_800_000_i64,
            "owner": owner(&[("o1", "I think my flight is late")]), "reply": null,
        }),
        json!({
            "fn": "extract", "userId": U1, "timezone": "Asia/Kolkata", "now": 1_781_524_800_000_i64,
            "owner": owner(&[("o1", "I think my flight is late")]), "reply": "{\"facts\":{}}",
        }),
    ]
}

/// The fake models of one op.
struct Fake {
    embeddings: Value,
    decisions: Value,
    replies: Mutex<VecDeque<Value>>,
    calls: Mutex<Vec<Value>>,
}

impl Fake {
    fn new(op: &Value) -> Self {
        Self {
            embeddings: op.get("embeddings").cloned().unwrap_or(json!({})),
            decisions: op.get("decisions").cloned().unwrap_or(json!({})),
            replies: Mutex::new(
                op.get("replies")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into(),
            ),
            calls: Mutex::new(Vec::new()),
        }
    }

    /// Record the call; the next scripted reply (null or none fails).
    fn answer(&self, call: &BackgroundCall) -> Result<String, String> {
        self.calls.lock().unwrap().push(call_json(call));
        match self.replies.lock().unwrap().pop_front() {
            None => Err("no scripted reply".into()),
            Some(Value::String(s)) => Ok(s),
            Some(_) => Err("model down".into()),
        }
    }
}

impl JudgeModels for Fake {
    fn embed(&self, text: &str) -> impl Future<Output = Result<Vec<f64>, String>> + Send {
        ready(
            self.embeddings
                .get(text)
                .and_then(Value::as_array)
                .map(|v| v.iter().map(|x| x.as_f64().unwrap()).collect())
                .ok_or_else(|| "provider down".to_owned()),
        )
    }

    // The decision module's confidence gate (`minConfidence` 0.85) is applied
    // here: Rust has no decision-model client yet, the judge takes its answer.
    fn decide(
        &self,
        candidate: &CandidateFact,
        _existing: &ScoredMemory,
    ) -> impl Future<Output = Option<String>> + Send {
        let d = self.decisions.get(&candidate.content);
        ready(
            d.filter(|d| d["confidence"].as_f64().unwrap() >= 0.85)
                .map(|d| d["choice"].as_str().unwrap().to_owned()),
        )
    }

    fn complete(
        &self,
        call: BackgroundCall,
    ) -> impl Future<Output = Result<String, String>> + Send {
        ready(self.answer(&call))
    }
}

fn call_json(call: &BackgroundCall) -> Value {
    let r = &call.request;
    json!({
        "model": r.model, "modelConfigName": call.model_config_name, "requestType": call.request_type,
        "messages": r.messages.iter().map(|m| json!({ "role": m.role.as_str(), "content": m.content })).collect::<Vec<_>>(),
        "temperature": r.temperature, "maxTokens": r.max_tokens, "responseFormat": r.response_format,
        "userId": r.user_id,
    })
}

fn verified(c: &Value) -> VerifiedFact {
    let kind = c["kind"]
        .as_str()
        .and_then(|k| MEMORY_KINDS.into_iter().find(|m| *m == k));
    let status = match c["status"].as_str().unwrap() {
        "observed" => "observed",
        "stated" => "stated",
        _ => "tentative",
    };
    Verified {
        candidate: CandidateFact {
            fact_type: c["factType"].as_str().unwrap().into(),
            content: c["content"].as_str().unwrap().into(),
            confidence: c["confidence"].as_f64().unwrap(),
            kind,
            expires_at: c["expiresAt"].as_i64(),
            quote: None,
            source_message_ids: Vec::new(),
        },
        basis: serde_json::from_value::<BasisIn>(c["basis"].clone())
            .unwrap()
            .into(),
        status,
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BasisIn {
    quote: String,
    source_message_ids: Vec<String>,
}

impl From<BasisIn> for QuoteBasis {
    fn from(b: BasisIn) -> Self {
        Self {
            quote: b.quote,
            source_message_ids: b.source_message_ids,
        }
    }
}

fn opt_str(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

async fn rust(db: &PgPool, op: &Value) -> Value {
    let fake = Fake::new(op);
    match op["fn"].as_str().unwrap() {
        "judge" => {
            let c = &op["ctx"];
            let ctx = JudgeContext {
                fail_on_error: c["failOnError"].as_bool().unwrap(),
                user_id: c["userId"].as_str().unwrap().into(),
                workspace_id: opt_str(&c["workspaceId"]),
                agent_scope: opt_str(&c["agentScope"]),
            };
            let candidates = op["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(verified)
                .collect();
            let (outcomes, error) =
                match judge_and_apply(db, &fake, PREAMBLE, candidates, &ctx).await {
                    Ok(o) => (o, Value::Null),
                    Err(e) => (Vec::new(), json!(e.to_string())),
                };
            let outcomes: Vec<Value> = outcomes
                .iter()
                .map(|o| {
                    json!({
                        "action": o.action, "content": o.candidate.candidate.content,
                        "confidence": o.candidate.candidate.confidence, "memoryId": o.memory_id,
                        "matchedAgainst": o.matched_against,
                    })
                })
                .collect();
            json!({ "outcomes": outcomes, "error": error, "calls": *fake.calls.lock().unwrap() })
        }
        "repair" => json!(
            repair_memories(db, op["now"].as_i64().unwrap())
                .await
                .unwrap()
        ),
        "extract" => {
            let input = ExtractorInput {
                owner: op["owner"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| OwnerTurn {
                        id: m["id"].as_str().unwrap().into(),
                        content: m["content"].as_str().unwrap().into(),
                    })
                    .collect(),
                context: op["context"]
                    .as_array()
                    .map(|c| {
                        c.iter()
                            .map(|t| {
                                (
                                    t["role"].as_str().unwrap().into(),
                                    t["content"].as_str().unwrap().into(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                user_id: op["userId"].as_str().unwrap().into(),
                now_ms: op["now"].as_i64().unwrap(),
                timezone: opt_str(&op["timezone"]),
            };
            let script = json!({ "replies": [op["reply"]] });
            let fake = Fake::new(&script);
            let facts =
                extract_facts_from_owner(db, &input, PREAMBLE, |call| ready(fake.answer(&call)))
                    .await
                    .unwrap();
            json!({ "facts": facts, "calls": *fake.calls.lock().unwrap() })
        }
        other => panic!("unknown op {other}"),
    }
}

fn node(pg: &Pg, ops: &[Value]) -> Vec<Value> {
    // The peer takes an extract op's reply from `replies`.
    let ops: Vec<Value> = ops
        .iter()
        .map(|op| {
            let mut op = op.clone();
            if op["fn"] == "extract" {
                op["replies"] = json!([op["reply"]]);
            }
            op
        })
        .collect();
    let out = node_command(
        &pg.url,
        &repo_root().join("rust/crates/octipus-memory/tests/memory-write-peer.ts"),
    )
    .arg(Value::Array(ops).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "memory write peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// Every `memories` row: ids as written, times as offsets from `t0`.
async fn dump(db: &PgPool, t0: i64) -> Vec<Value> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT json_build_object(
             'id', id::text, 'userId', user_id::text, 'workspaceId', workspace_id::text,
             'agentScope', agent_scope, 'factType', fact_type, 'kind', kind, 'content', content,
             'embedding', embedding::text, 'embeddingVersion', embedding_version,
             'sourceMessageId', source_message_id::text, 'sourceQuote', source_quote, 'status', status,
             'archiveReason', archive_reason, 'confidence', confidence::text,
             'supersededBy', superseded_by::text, 'accessCount', access_count,
             'expiresOffset', floor(extract(epoch FROM expires_at) * 1000)::bigint - $1,
             'retired', valid_until IS NOT NULL, 'untilExpiry', valid_until = expires_at)::text
           FROM memories",
    )
    .bind(t0)
    .fetch_all(db)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(t,)| serde_json::from_str(&t).unwrap())
        .collect()
}

fn walk(v: &mut Value, names: &HashMap<String, String>) {
    match v {
        Value::String(s) => {
            if let Some(n) = names.get(s.as_str()) {
                *s = n.clone();
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| walk(x, names)),
        Value::Object(o) => o.values_mut().for_each(|x| walk(x, names)),
        Value::Number(n) => {
            *n = serde_json::Number::from_f64(n.as_f64().unwrap()).unwrap();
        }
        _ => {}
    }
}

/// New row ids become `new:<content>`, numbers f64, rows sorted.
fn normalise(results: &mut Value, rows: &mut [Value]) {
    let seeded: Vec<String> = corpus().iter().map(|r| mem(r.0)).collect();
    let names: HashMap<String, String> = rows
        .iter()
        .filter_map(|r| {
            let id = r["id"].as_str()?.to_owned();
            (!seeded.contains(&id)).then(|| (id, format!("new:{}", r["content"].as_str().unwrap())))
        })
        .collect();
    walk(results, &names);
    for r in rows.iter_mut() {
        walk(r, &names);
    }
    rows.sort_by_key(ToString::to_string);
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

/// A seed anchor: now, to the second (so `LIVE`'s `now()` sees the corpus as seeded).
fn anchor() -> i64 {
    let ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    ms - ms % 1000
}

/// Rust's results and rows on its own seeded database, normalised.
async fn rust_run(t0: i64) -> Value {
    let (_pg, db) = seeded(t0).await;
    let mut results = Vec::new();
    for op in ops(t0) {
        results.push(rust(&db, &op).await);
    }
    let mut results = Value::Array(results);
    let mut rows = dump(&db, t0).await;
    normalise(&mut results, &mut rows);
    json!({ "results": results, "rows": rows })
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/memory-write.json (record with RECORD_MEMORY_WRITE_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

/// Node and Rust on identical databases: equal results, calls and rows; and
/// Node's answer is still the recorded fixture.
#[tokio::test]
async fn rust_writes_like_node() {
    let t0 = anchor();
    let (pg, db) = seeded(t0).await;
    let mut from_node = Value::Array(node(&pg, &ops(t0)));
    let mut node_rows = dump(&db, t0).await;
    normalise(&mut from_node, &mut node_rows);
    let node = json!({ "results": from_node, "rows": node_rows });
    drop((db, pg));
    let got = rust_run(t0).await;
    assert!(
        got == node,
        "Rust differs from Node at {:?}",
        first_diff(&got, &node, "")
    );
    if std::env::var_os("RECORD_MEMORY_WRITE_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node,
        recorded(),
        "Node's writes moved away from the recorded fixture"
    );
}

/// Rust alone against the recorded Node answer (survives the removal of src/).
#[tokio::test]
async fn rust_writes_like_the_recorded_fixture() {
    let got = rust_run(anchor()).await;
    let want = recorded();
    assert!(
        got == want,
        "Rust differs from the recorded fixture at {:?}",
        first_diff(&got, &want, "")
    );
}

/// The fixture exercises what it claims: every judge action, the decision
/// model and the LLM judge, both repair passes, and expiries on DST days.
#[test]
fn fixture_is_not_degenerate() {
    let want = recorded();
    let judged = &want["results"][0];
    let actions: Vec<&str> = judged["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["action"].as_str().unwrap())
        .collect();
    for a in ["ADD", "UPDATE", "DELETE", "NOOP"] {
        assert!(actions.contains(&a), "no {a} in {actions:?}");
    }
    assert_eq!(judged["calls"].as_array().unwrap().len(), 4);
    assert!(want["results"][1]["error"].is_string());
    assert!(want["results"][2]["error"].is_string());
    let repaired = &want["results"][3];
    assert!(repaired["expired"].as_f64().unwrap() >= 1.0);
    assert!(repaired["merged"].as_f64().unwrap() >= 3.0);
    let berlin = &want["results"][4]["facts"];
    assert_eq!(berlin.as_array().unwrap().len(), 2);
    // End of 29 March in Berlin, after the clocks went forward: 21:59:59.999Z.
    assert_eq!(berlin[0]["expiresAt"], json!(1_774_821_599_999.0));
}

/// A second sweep must neither rewrite survivors nor count archived rows again.
#[tokio::test]
async fn repair_is_idempotent() {
    let t0 = 1_800_000_000_000;
    let (_pg, db) = seeded(t0).await;
    let first = repair_memories(&db, t0).await.unwrap();
    assert_eq!((first.expired, first.merged), (1, 3));
    let before = dump(&db, t0).await;
    let second = repair_memories(&db, t0).await.unwrap();
    assert_eq!((second.expired, second.merged), (0, 0));
    assert_eq!(dump(&db, t0).await, before);
}

/// Expiry includes the exact millisecond, but never the following one.
#[tokio::test]
async fn repair_expiry_has_an_inclusive_millisecond_boundary() {
    let t0 = 1_800_000_000_000;
    let (_pg, db) = seeded(t0).await;
    sqlx::query("UPDATE memories SET expires_at = NULL")
        .execute(&db)
        .await
        .unwrap();
    for (n, offset) in [(1, -1_i64), (2, 0), (3, 1)] {
        sqlx::query(
            "UPDATE memories SET content = id::text,
             expires_at = timestamptz 'epoch' + $1::bigint * interval '1 millisecond'
             WHERE id = $2::uuid",
        )
        .bind(t0 + offset)
        .bind(mem(n))
        .execute(&db)
        .await
        .unwrap();
    }
    assert_eq!(repair_memories(&db, t0).await.unwrap().expired, 2);
    for (n, expected) in [(1, Some(t0 - 1)), (2, Some(t0)), (3, None)] {
        let retired: Option<i64> = sqlx::query_scalar(
            "SELECT floor(extract(epoch FROM valid_until) * 1000)::bigint
             FROM memories WHERE id = $1::uuid",
        )
        .bind(mem(n))
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(retired, expected, "memory {n}");
    }
    assert_eq!(repair_memories(&db, t0 + 1).await.unwrap().expired, 1);
    assert_eq!(repair_memories(&db, t0 + 1).await.unwrap().expired, 0);
}

#[tokio::test]
async fn calendar_days_span_dst_and_invalid_inputs_fall_back_to_utc() {
    use octipus_memory::timezone::{date_only_to_end_of_day, owner_timezone};

    let (_pg, db) = seeded(1_800_000_000_000).await;
    for (before, day, hours) in [
        ("2026-03-28", "2026-03-29", 23),
        ("2026-10-24", "2026-10-25", 25),
    ] {
        let before = date_only_to_end_of_day(&db, before, "Europe/Berlin")
            .await
            .unwrap()
            .unwrap();
        let end = date_only_to_end_of_day(&db, day, "Europe/Berlin")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end - before, hours * 3_600_000);
    }
    let utc = date_only_to_end_of_day(&db, "2026-03-29", "UTC")
        .await
        .unwrap();
    for zone in ["Mars/Base", "+02:00", "UTC+2", ""] {
        assert_eq!(
            date_only_to_end_of_day(&db, "2026-03-29", zone)
                .await
                .unwrap(),
            utc
        );
    }
    for date in ["", "2026-3-29", "2026-03-29T00:00:00Z", "２０２６-03-29"] {
        assert_eq!(
            date_only_to_end_of_day(&db, date, "UTC").await.unwrap(),
            None
        );
    }
    assert_eq!(owner_timezone(&db, U2).await, "UTC");
    assert_eq!(owner_timezone(&db, "not-a-uuid").await, "UTC");
}
