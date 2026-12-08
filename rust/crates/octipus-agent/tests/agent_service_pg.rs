//! The rows a `chat.send` turn leaves, against Node's.
//!
//! Runs the recorded turn of `conformance/baseline/25-gateway-ws.json`
//! through the agent service on a throwaway Postgres migrated with the
//! repository's migrations (Docker; the container is labelled
//! `octipus-rust-test=1` and removed when the test ends) and compares the
//! session's `messages`, `sessions`, `swarm_nodes`, `agents` and `cost_log` rows with Node's
//! (`rows` in `tests/agent_service_fixture.json`) after the conformance
//! normalization. What the root prompt composition and the worker's
//! transcript store add (the user row's `promptComposition` /
//! `promptContext`, the session's `context` and `native_conversation`) is not
//! written by this item and is left out; see `docs/handoffs/b04ea41d.md`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::large_futures
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Pg, repo_root};
use octipus_agent::agent_manager::AgentManager;
use octipus_agent::hub::Hub;
use octipus_agent::persistence::AgentPersistence;
use octipus_agent::root_turn::{RootTurnRunner, bridge_agent_events};
use octipus_agent::service::{
    AgentService, ChatConnection, ChatSend, ChatStore, PgChatStore, RootAgent, RootAgentFactory,
    TurnPlan,
};
use octipus_agent::{Agent, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig};
use octipus_models::{Dialect, Provider};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

const U: &str = "6f1d3a52-6a35-4a8c-9a59-0c3b0c7a9e11";
const W: &str = "7a2e4b63-7b46-4b9d-8a6a-1d4c1d8b0f22";
const S: &str = "0d9c7b6e-2f5c-4d1a-8b3e-7a6f5e4d3c2b";

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn rows(pool: &PgPool, sql: &str) -> Vec<Value> {
    let text: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT to_jsonb(t)::text FROM ({sql}) t"
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    text.iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect()
}

fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Both sides alike: ids, clock readings and the values the conformance
/// snapshot redacts become placeholders; `drop` keys are removed.
fn normalize(table: &[Value], labels: &[(&str, &str)], drop: &[&str]) -> Vec<String> {
    let mut text = Value::Array(table.to_vec()).to_string();
    for (from, to) in labels {
        text = text.replace(from, to);
    }
    let mut table: Vec<Value> = serde_json::from_str(&text).unwrap();
    for row in &mut table {
        let m = row.as_object_mut().unwrap();
        for k in drop {
            if let Some((outer, inner)) = k.split_once('.') {
                if let Some(Value::Object(o)) = m.get_mut(outer) {
                    o.remove(inner);
                }
            } else {
                m.remove(*k);
            }
        }
        for (k, v) in m.iter_mut() {
            if v.is_null() {
                continue;
            }
            if k.ends_with("_at") {
                *v = json!("<time>");
            }
            if ["brief_hash", "token_cap", "tokens_used"].contains(&k.as_str()) {
                *v = json!("<redacted>");
            }
            if k == "wall_clock_cap_ms" {
                *v = json!("<num>");
            }
        }
    }
    let mut out: Vec<String> = table.iter().map(|r| sorted(r).to_string()).collect();
    out.sort();
    out
}

struct FakeFactory(String);

impl RootAgentFactory for FakeFactory {
    type Model = Provider;
    fn build(&self, _plan: &TurnPlan<'_>) -> Result<RootAgent<Provider>, String> {
        let provider = Provider::new(
            "openai",
            Dialect::OpenAi,
            format!("{}/v1", self.0),
            Some("k".into()),
        )
        .map_err(|e| e.to_string())?;
        let config = LoopConfig {
            model: "fake-model".into(),
            max_iterations: 10,
            context_window: 128_000,
            max_token_budget: 0,
            tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
            retry_backoff: Duration::from_millis(1),
        };
        Ok(RootAgent {
            agent: Agent::new(provider, config, "You are Octipus.", Vec::new()),
            model: "fake-model".into(),
            model_name: Some("custom-openai fake-model".into()),
            provider: "custom-openai".into(),
            lite: true,
        })
    }
}

#[tokio::test]
async fn a_chat_send_turn_writes_nodes_rows() {
    let fx: Value = serde_json::from_str(
        &std::fs::read_to_string(manifest().join("tests/agent_service_fixture.json")).unwrap(),
    )
    .unwrap();
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations = octipus_db::read_migrations(&repo_root().join("src/db/migrations")).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    // As `POST /sessions {channel: 'api'}` leaves it.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{U}', 'u', 'u@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W}', '{U}', 'personal', 'A', 'a', '/w/a');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id, title, status)
              VALUES ('{S}', '{U}', 'api', 'api', '{W}', 'api conversation', 'active');
         INSERT INTO model_config (name, provider, model_id, endpoint, cost_per_input_token, cost_per_output_token, is_enabled, is_default)
              VALUES ('custom-openai fake-model', 'custom-openai', 'fake-model', 'http://fake/v1', 0, 0, true, true);"
    )))
    .execute(&pool)
    .await
    .unwrap();

    // The conformance fake provider with its default script.
    let root = manifest().join("../../..");
    let mut fake = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(manifest().join("../octipus-models/tests/fake-provider-peer.ts"))
        .arg(std::fs::read_to_string(root.join("conformance/scenarios/default.json")).unwrap())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the repository's node_modules (tsx) is required");
    let mut url = String::new();
    BufReader::new(fake.stdout.as_mut().unwrap())
        .read_line(&mut url)
        .await
        .unwrap();

    let hub = Hub::new(500);
    let manager = AgentManager::new(4);
    bridge_agent_events(&manager, &hub);
    let persistence = AgentPersistence::attach(pool.clone(), &manager).unwrap();
    let runner = RootTurnRunner::new(hub, manager).with_pool(pool.clone());
    let store: Arc<dyn ChatStore> = Arc::new(PgChatStore(pool.clone()));
    let service = AgentService::new(runner, store, FakeFactory(url.trim().to_owned()));
    let replies = Mutex::new(Vec::new());
    let mut send = fx["chat"]["send"].clone();
    send["sessionId"] = json!(S);
    service
        .chat_send(
            &ChatConnection {
                connection_id: "c".into(),
                user_id: U.into(),
                client_type: "webchat".into(),
            },
            ChatSend::from_frame(&send),
            &|v| replies.lock().unwrap().push(v),
        )
        .await;
    drop(fake.stdin.take());
    let mut report = String::new();
    fake.stdout
        .as_mut()
        .unwrap()
        .read_to_string(&mut report)
        .await
        .unwrap();
    assert!(fake.wait().await.unwrap().success());
    persistence.flush().await;
    let agent: String = sqlx::query_scalar("SELECT id FROM swarm_nodes")
        .fetch_one(&pool)
        .await
        .unwrap();

    let labels = [
        (agent.as_str(), "<hex>"),
        (S, "<uuid:220>"),
        (U, "<user>"),
        ("<uuid:130>", "<user>"),
        (W, "<ws>"),
        ("<uuid:135>", "<ws>"),
    ];
    let node = |t: &str| fx["rows"][t].as_array().unwrap().clone();

    // messages: equal but the user row's prompt composition (not written here).
    let mut got = rows(
        &pool,
        &format!("SELECT * FROM messages WHERE session_id = '{S}'"),
    )
    .await;
    let mut want = node("messages");
    for t in [&mut got, &mut want] {
        for r in t.iter_mut() {
            r["id"] = json!("<uuid>");
        }
    }
    let skip = ["metadata.promptComposition", "metadata.promptContext"];
    assert_eq!(
        normalize(&got, &labels, &skip),
        normalize(&want, &labels, &skip)
    );
    // Node's user row carries both; nothing else of the rows differs.
    let user_meta = &node("messages")
        .into_iter()
        .find(|r| r["role"] == "user")
        .unwrap()["metadata"];
    assert!(
        user_meta.get("promptComposition").is_some() && user_meta.get("promptContext").is_some()
    );

    // sessions: equal but the prompt composition's context and the worker's
    // native transcript.
    let got = rows(&pool, &format!("SELECT * FROM sessions WHERE id = '{S}'")).await;
    let skip = ["context", "native_conversation"];
    assert_eq!(
        normalize(&got, &labels, &skip),
        normalize(&node("sessions"), &labels, &skip)
    );

    // The root swarm node: equal, tokens included.
    let got = rows(&pool, "SELECT * FROM swarm_nodes").await;
    assert_eq!(got[0]["tokens_used"], json!(125));
    assert_eq!(
        normalize(&got, &labels, &[]),
        normalize(&node("swarm_nodes"), &labels, &[])
    );

    // agents: equal but `topic`, Node's model lane (`everyday`), which the
    // root's model selection sets (not ported here; Rust writes `general`).
    let got = rows(&pool, "SELECT * FROM agents").await;
    let skip = ["topic", "duration_ms"];
    assert_eq!(
        normalize(&got, &labels, &skip),
        normalize(&node("agents"), &labels, &skip)
    );

    // cost_log: the root's one model call, priced from the model row, as
    // Node's instrumented provider writes it; session.stats sums these.
    let mut got = rows(
        &pool,
        &format!("SELECT * FROM cost_log WHERE session_id = '{S}'"),
    )
    .await;
    let mut want = node("cost_log");
    for t in [&mut got, &mut want] {
        for r in t.iter_mut() {
            r["id"] = json!("<uuid>");
        }
    }
    assert_eq!(
        normalize(&got, &labels, &[]),
        normalize(&want, &labels, &[])
    );
    let stats = PgChatStore(pool.clone()).session_stats(S).await.unwrap();
    assert_eq!(
        (stats.input_tokens, stats.output_tokens, stats.request_count),
        (100, 25, 1)
    );

    drop(pool);
    drop(pg);
}
