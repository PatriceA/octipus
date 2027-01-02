//! The rows a `chat.send` turn leaves, against Node's.
//!
//! Runs the `chat.send` turn recorded from Node through the agent service on a throwaway Postgres migrated with the
//! repository's migrations (Docker; the container is labelled
//! `octipus-rust-test=1` and removed when the test ends) and compares the
//! session's `messages`, `sessions`, `swarm_nodes`, `agents` and `cost_log` rows with Node's
//! (`rows` in `tests/agent_service_fixture.json`) after the conformance
//! normalization, the root composed by [`ComposingFactory`]: the user row's
//! `promptContext` / `promptComposition`, the session's `context`
//! (`staticPrompt`, `toolGroups`) and `native_conversation`, and the lane as
//! the agent's `topic` included. The workspace root has the length of the
//! recording's, so the composition's sizes are Node's.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::large_futures
)]

use crate::common;
use crate::fake_provider;
use fake_provider::FakeProvider;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Pg, repo_root};
use octipus_agent::agent_manager::AgentManager;
use octipus_agent::hub::Hub;
use octipus_agent::persistence::AgentPersistence;
use octipus_agent::root_turn::{RootTurnRunner, bridge_agent_events};
use octipus_agent::service::{
    AgentService, ChatConnection, ChatSend, ChatStore, ComposingFactory, PgChatStore, RootModel,
};
use octipus_agent::{DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig};
use octipus_models::{Dialect, Provider};
use serde_json::{Value, json};
use sqlx::PgPool;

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

/// The conformance fake provider's model row, as `PATCH /models` leaves it
/// (lite tier, 128k window).
fn fake_model(url: &str) -> Result<RootModel<Provider>, String> {
    let client = Provider::new(
        "openai",
        Dialect::OpenAi,
        format!("{url}/v1"),
        Some("k".into()),
    )
    .map_err(|e| e.to_string())?;
    Ok(RootModel {
        client,
        config: LoopConfig {
            model: "fake-model".into(),
            max_iterations: 10,
            context_window: 128_000,
            max_token_budget: 0,
            tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
            retry_backoff: Duration::from_millis(1),
        },
        model: "fake-model".into(),
        model_name: Some("custom-openai fake-model".into()),
        model_from_workspace: false,
        provider: "custom-openai".into(),
        lite: true,
        // The recording is older than the direct file tools.
        cli: true,
        context_window: Some(128_000),
    })
}

/// Clock readings as the conformance snapshot masks them: time keys
/// (`measuredAt`, `createdAt`, `timestamp`) and dates inside text.
fn mask_clocks(v: &mut Value) {
    let http = regex::Regex::new(
        r"\b(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT\b",
    )
    .unwrap();
    let iso = regex::Regex::new(
        r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}(:?\d{2})?)?\b",
    )
    .unwrap();
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if ["measuredAt", "createdAt", "timestamp"].contains(&k.as_str()) && x.is_string() {
                    *x = json!("<time>");
                } else {
                    mask_clocks(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask_clocks),
        Value::String(t) => {
            *t = iso
                .replace_all(&http.replace_all(t, "<http-date>"), "<ts>")
                .into_owned();
        }
        _ => {}
    }
}

// The fixture measures a 70-unit workspace prefix. Keep its temporary
// parent inside the short checkout, independently of command-scoped TMPDIR.
fn fixture_workspace_prefix(base: &std::path::Path) -> Result<String, String> {
    let base = base.display().to_string();
    let width = base.encode_utf16().count();
    let padding = 69_usize.checked_sub(width).ok_or_else(|| {
        format!("fixture workspace parent uses {width} UTF-16 units; maximum is 69")
    })?;
    Ok(format!("{base}/{}", "w".repeat(padding)))
}

#[test]
fn fixture_workspace_padding_handles_unicode_and_rejects_long_parents() {
    for base in [
        "/".to_owned(),
        "/🙂".to_owned(),
        format!("/{}", "w".repeat(67)),
        format!("/{}", "w".repeat(68)),
    ] {
        let work = fixture_workspace_prefix(std::path::Path::new(&base)).unwrap();
        assert_eq!(work.encode_utf16().count(), 70);
        assert!(work.starts_with(&base));
    }
    for width in [70, 1024] {
        let base = format!("/{}", "w".repeat(width - 1));
        assert_eq!(
            fixture_workspace_prefix(std::path::Path::new(&base)).unwrap_err(),
            format!("fixture workspace parent uses {width} UTF-16 units; maximum is 69")
        );
    }
}

/// Differs from Node on purpose: `run_skill_script` refuses JavaScript (D14),
/// so its description is 22 characters (6 tokens) shorter than Node's.
fn python_only_skill_scripts(messages: &mut [Value]) {
    let composition = messages
        .iter_mut()
        .find_map(|m| m.pointer_mut("/metadata/promptComposition"))
        .unwrap();
    let less = |v: &mut Value, n: i64| *v = json!(v.as_i64().unwrap() - n);
    less(&mut composition["totals"]["tokens"], 6);
    less(&mut composition["totals"]["prefixTokens"], 6);
    let tool = composition["sections"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["label"] == "run_skill_script")
        .unwrap();
    less(&mut tool["chars"], 22);
    less(&mut tool["tokens"], 6);
}

/// Differs from Node on purpose: the `companion__start_thread` and
/// `propose_schedule` tools, and the 84
/// characters (21 tokens) of the general prompt that say when to use it.
fn offers_schedules(messages: &mut [Value]) {
    let composition = messages
        .iter_mut()
        .find_map(|m| m.pointer_mut("/metadata/promptComposition"))
        .unwrap();
    let more = |v: &mut Value, n: i64| *v = json!(v.as_i64().unwrap() + n);
    more(&mut composition["registeredToolCount"], 2);
    more(&mut composition["totals"]["tokens"], 21);
    more(&mut composition["totals"]["prefixTokens"], 21);
    let prompt = composition["sections"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|s| s["label"] == "general role prompt (lite)")
        .unwrap();
    more(&mut prompt["chars"], 84);
    more(&mut prompt["tokens"], 21);
}

/// The lite catalog also advertises `request_secret`. Its schema takes third
/// place by size, moving `collect_children` into the grouped tools.
fn offers_vault_drafts(messages: &mut [Value]) {
    let c = messages
        .iter_mut()
        .find_map(|m| m.pointer_mut("/metadata/promptComposition"))
        .unwrap();
    let more = |v: &mut Value, n: i64| *v = json!(v.as_i64().unwrap() + n);
    more(&mut c["registeredToolCount"], 1);
    more(&mut c["toolCount"], 1);
    for total in ["tokens", "prefixTokens"] {
        more(
            &mut c["totals"][total],
            super::agent_service::VAULT_DRAFT_TOKENS,
        );
    }
    let sections = c["sections"].as_array_mut().unwrap();
    let guidance = sections
        .iter_mut()
        .find(|s| s["label"] == "Vault guidance")
        .unwrap();
    guidance["chars"] = json!(2744);
    guidance["tokens"] = json!(686);
    let at = sections
        .iter()
        .position(|s| s["label"] == "spawn_child")
        .unwrap();
    sections.insert(at, json!({"category":"tools","tier":"tools","label":"request_secret","chars":2565,"tokens":642}));
    sections.retain(|s| s["label"] != "collect_children");
    let rest = sections
        .iter_mut()
        .find(|s| s["label"] == "5 more tools")
        .unwrap();
    rest["label"] = json!("6 more tools");
    rest["note"] = json!(format!(
        "collect_children, {}",
        rest["note"].as_str().unwrap()
    ));
    rest["count"] = json!(6);
    rest["chars"] = json!(2256);
    rest["tokens"] = json!(564);
}

/// The prompt names the everyday calls with their arguments, and `list_tools`
/// says it returns argument names.
fn names_calls(messages: &mut [Value]) {
    let c = messages
        .iter_mut()
        .find_map(|m| m.pointer_mut("/metadata/promptComposition"))
        .unwrap();
    let more = |v: &mut Value, n: i64| *v = json!(v.as_i64().unwrap() + n);
    for total in ["tokens", "prefixTokens"] {
        more(
            &mut c["totals"][total],
            super::agent_service::NAMED_CALL_TOKENS,
        );
    }
    for (label, chars, tokens) in [
        ("general role prompt (lite)", 361 + 68, 90 + 17),
        ("list_tools", 27, 7),
    ] {
        let section = c["sections"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|s| s["label"] == label)
            .unwrap();
        more(&mut section["chars"], chars);
        more(&mut section["tokens"], tokens);
    }
    // Text memory makes remember_this visible. Its schema pushes list_tools
    // out of the largest ten into the grouped remainder.
    more(&mut c["toolCount"], 1);
    let sections = c["sections"].as_array_mut().unwrap();
    let at = sections
        .iter()
        .position(|v| v["label"] == "run_test_container")
        .unwrap();
    sections.insert(at,json!({"category":"tools","tier":"tools","label":"remember_this","chars":1645,"tokens":412}));
    sections.retain(|v| v["label"] != "list_tools");
    let rest = sections
        .iter_mut()
        .find(|v| v["label"] == "6 more tools")
        .unwrap();
    rest["label"] = json!("7 more tools");
    rest["note"] = json!(format!("list_tools, {}", rest["note"].as_str().unwrap()));
    rest["count"] = json!(7);
    rest["chars"] = json!(2949);
    rest["tokens"] = json!(738);
}

#[tokio::test]
async fn a_chat_send_turn_writes_nodes_rows() {
    let fx: Value = serde_json::from_str(
        &std::fs::read_to_string(manifest().join("tests/agent_service_fixture.json")).unwrap(),
    )
    .unwrap();
    let pg = Pg::migrated();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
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

    // The scripted provider with the recording's default script.
    let script = manifest().join("tests/fixtures/default-script.json");
    let script = std::fs::read_to_string(script).unwrap();
    let fake = FakeProvider::start(serde_json::from_str(&script).unwrap()).await;

    let hub = Hub::new(500);
    let manager = AgentManager::new(4);
    bridge_agent_events(&manager, &hub);
    let persistence = AgentPersistence::attach(pool.clone(), &manager).unwrap();
    let runner = RootTurnRunner::new(hub, manager).with_pool(pool.clone());
    let store: Arc<dyn ChatStore> = Arc::new(PgChatStore(pool.clone()));
    // The recording's workspace root: `<work>/workspace/users/<user>/…`,
    // its `<work>` 70 characters long (Node measured the listing at 1035).
    let tmp = tempfile::Builder::new()
        .prefix("w")
        .tempdir_in(repo_root().canonicalize().unwrap())
        .unwrap();
    let work = fixture_workspace_prefix(tmp.path()).unwrap();
    let files = PathBuf::from(format!(
        "{work}/workspace/users/{U}/workspaces/default/files"
    ));
    std::fs::create_dir_all(&files).unwrap();
    let url = fake.url.clone();
    let factory = ComposingFactory::new(
        move |_| fake_model(&url),
        move |_| files.clone(),
        // Node advertised the skill-bundle tools unconditionally.
        vec!["skill_bundles".into()],
        // A fresh install, as recorded: no module on.
        Vec::new(),
    );
    let service = AgentService::new(runner, store, factory);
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
    fake.finish();
    persistence.flush().await;
    let agent: String = sqlx::query_scalar("SELECT id FROM swarm_nodes")
        .fetch_one(&pool)
        .await
        .unwrap();

    let ids: Vec<(String, String)> =
        sqlx::query_as("SELECT role::text, id::text FROM messages WHERE session_id = $1::uuid")
            .bind(S)
            .fetch_all(&pool)
            .await
            .unwrap();
    let node_id = |role: &str| {
        fx["rows"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == role)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let msg_labels: Vec<(String, String)> = ids
        .iter()
        .map(|(role, id)| (id.clone(), node_id(role)))
        .collect();
    let mut labels = vec![
        (work.as_str(), "<work>"),
        (agent.as_str(), "<hex>"),
        (S, "<uuid:220>"),
        (U, "<user>"),
        ("<uuid:130>", "<user>"),
        (W, "<ws>"),
        ("<uuid:135>", "<ws>"),
    ];
    labels.extend(msg_labels.iter().map(|(a, b)| (a.as_str(), b.as_str())));
    let node = |t: &str| fx["rows"][t].as_array().unwrap().clone();

    // messages: equal, the user row's prompt context and composition included.
    let mut got = rows(
        &pool,
        &format!("SELECT * FROM messages WHERE session_id = '{S}'"),
    )
    .await;
    let mut want = node("messages");
    python_only_skill_scripts(&mut want);
    offers_schedules(&mut want);
    offers_vault_drafts(&mut want);
    names_calls(&mut want);
    let registered = want
        .iter_mut()
        .find_map(|m| m.pointer_mut("/metadata/promptComposition/registeredToolCount"))
        .unwrap();
    // The Rust catalog adds 18 browser and two visual analysis handlers.
    *registered = json!(registered.as_u64().unwrap() + 20);
    for t in [&mut got, &mut want] {
        for r in t.iter_mut() {
            r["id"] = json!("<uuid>");
            mask_clocks(r);
        }
    }
    assert_eq!(
        normalize(&got, &labels, &[]),
        normalize(&want, &labels, &[])
    );

    // sessions: equal, the composed context and the native conversation
    // snapshot included; its prefix fingerprint is masked as Node's is.
    let mut got = rows(&pool, &format!("SELECT * FROM sessions WHERE id = '{S}'")).await;
    let fp = got[0]["native_conversation"]["prefixFingerprint"]
        .as_str()
        .unwrap();
    assert!(
        fp.len() == 32 && fp.bytes().all(|b| b.is_ascii_hexdigit()),
        "{fp}"
    );
    got[0]["native_conversation"]["prefixFingerprint"] = json!("<hex>");
    let mut want = node("sessions");
    for t in [&mut got, &mut want] {
        t.iter_mut().for_each(mask_clocks);
    }
    // Columns added after Node's rows were saved.
    assert!(got[0]["snoozed_until"].is_null() && got[0]["settled_at"].is_null());
    // So was the lane the conversation keeps its model by.
    assert_eq!(
        got[0]["context"]
            .as_object_mut()
            .unwrap()
            .remove("modelLane"),
        Some(json!({"generation": "", "lane": "everyday"}))
    );
    let added = ["snoozed_until", "settled_at"];
    assert_eq!(
        normalize(&got, &labels, &added),
        normalize(&want, &labels, &added)
    );

    // The root swarm node: equal, tokens included.
    let got = rows(&pool, "SELECT * FROM swarm_nodes").await;
    assert_eq!(got[0]["tokens_used"], json!(125));
    assert_eq!(
        normalize(&got, &labels, &[]),
        normalize(&node("swarm_nodes"), &labels, &[])
    );

    // agents: equal, the lane (`everyday`) as the topic included.
    let got = rows(&pool, "SELECT * FROM agents").await;
    let skip = ["duration_ms"];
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
