//! The registry's persistence, the boot pass, the permission manager and the
//! narration bridge against a throwaway Postgres migrated with the
//! repository's migrations (Docker; containers labelled `octipus-rust-test=1`
//! and removed on drop).
//!
//! - `writes_the_node_recorded_turn_rows`: the `agents`, `agent_events`,
//!   `swarm_nodes`, `audit_log` rows and session keys of the gateway-ws
//!   `chat.send` turn Node recorded (`fixtures/agent-rows-node.json`), written by the Rust registry
//!   for the same events, equal after the conformance normalization.
//! - `boot_reconciles_a_crashed_ledger_like_node` and
//!   `permission_round_trip_matches_node`: rows and events equal, after
//!   normalization, to the ones saved from Node for the same seed and calls
//!   (`fixtures/agent-persist-boot.json`,
//!   `fixtures/node-answers/permissions.json`).
//! - zombie stop, DB cascade, stop rows, content-storage-off and Companion
//!   muting, `stop_all`, the environment recheck, admission, the reaper's
//!   view of the registry, swarm events and narration on the hub.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::items_after_statements
)]

use crate::common;
use crate::saved;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Pg, repo_root};
use futures_util::future::BoxFuture;
use octipus_agent::agent_manager::{
    AgentEventKind, AgentManager, AgentStatus, SpawnAdmission, SpawnOptions, SpawnRefused,
    SpendCheck,
};
use octipus_agent::hub::{GatewayEvent, Hub};
use octipus_agent::narration::{NarrationSource, PgNarrationSource, install_narration_bridge};
use octipus_agent::permissions::{
    ApprovalRequest, PermissionManager, SettleError, bridge_permissions,
};
use octipus_agent::persistence::{
    AgentPersistence, AmbientOrigin, HubSwarmEvents, boot, create_root_node, finish_root_node,
    resolve_agent_origin,
};
use octipus_agent::swarm::{
    LevelDefaults, NodeBudget, PgSwarmStore, SwarmEvent, SwarmEvents, Workers,
};
use octipus_agent::{Agent, ChatModel, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig};
use octipus_models::{ClassifiedError, Completion, Request, Usage};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "00000000-0000-4000-8000-0000000000a1";
const U2: &str = "00000000-0000-4000-8000-0000000000a2";
const W: &str = "00000000-0000-4000-8000-0000000000b1";
const S: &str = "00000000-0000-4000-8000-0000000000c1";
const RUN: &str = "run_00000000-0000-4000-8000-0000000000d1";
const REPLY: &str = "Conformance fake reply.";
const MESSAGE: &str = "Reply with just the word \"ok\".";

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::migrated();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test'), ('{U2}', 'u2', 'u2@example.test');
             INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W}', '{U1}', 'personal', 'A', 'a', '/w/a');
             INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id) VALUES ('{S}', '{U1}', 'webchat', 'c1', '{W}');"
        ),
    )
    .await;
    (pg, pool)
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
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

/// The conformance snapshot rules this suite's tables need, applied to Rust
/// rows and (idempotently) to Node's already-normalized ones, then `labels`
/// for the ids, rows sorted.
fn normalize(mut table: Vec<Value>, labels: &[(&str, &str)]) -> Vec<Value> {
    fn walk(v: &mut Value, labels: &[(&str, &str)]) {
        match v {
            Value::Object(o) => {
                o.remove("id_serial");
                for (k, val) in o.iter_mut() {
                    let key = k.as_str();
                    if val.is_null() {
                        continue;
                    }
                    if key.ends_with("_at") {
                        *val = json!("<time>");
                    } else if matches!(
                        key,
                        "duration_ms" | "wall_clock_cap_ms" | "duration" | "durationMs"
                    ) {
                        *val = json!("<num>");
                    } else if matches!(
                        key,
                        "brief_hash" | "token_cap" | "tokens_used" | "totalTokensUsed"
                    ) {
                        *val = json!("<redacted>");
                    } else {
                        walk(val, labels);
                    }
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| walk(x, labels)),
            Value::String(s) => {
                for (from, to) in labels {
                    if s == from {
                        (*to).clone_into(s);
                    }
                }
            }
            _ => {}
        }
    }
    for row in &mut table {
        walk(row, labels);
        *row = sorted_keys(row);
    }
    table.sort_by_key(Value::to_string);
    table
}

/// Keys in order (jsonb order): `preserve_order` keeps insertion order.
fn sorted_keys(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted_keys(&o[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// Node's fixture, the baseline copy while the baseline exists.
fn node_rows() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(manifest().join("tests/fixtures/agent-rows-node.json")).unwrap(),
    )
    .unwrap()
}

/// Node's labels for the turn's ids, read off its agent row and events.
fn node_labels(f: &Value) -> Vec<(String, &'static str)> {
    let agent = &f["agents"][0];
    vec![
        (f["session"].as_str().unwrap().to_owned(), "S"),
        (agent["user_id"].as_str().unwrap().to_owned(), "U"),
        (agent["workspace_id"].as_str().unwrap().to_owned(), "W"),
        (
            f["agent_events"][0]["run_id"].as_str().unwrap().to_owned(),
            "RUN",
        ),
    ]
}

fn turn_options() -> SpawnOptions {
    SpawnOptions {
        session_id: S.into(),
        user_id: U1.into(),
        workspace_id: Some(W.into()),
        topic: "everyday".into(),
        model: "fake-model".into(),
        model_name: Some("custom-openai fake-model".into()),
        role: "general".into(),
        root: true,
        run_id: Some(RUN.into()),
        origin: Some(resolve_agent_origin(
            None,
            "user",
            Some("webchat"),
            &AmbientOrigin::default(),
        )),
        ..SpawnOptions::default()
    }
}

/// The turn's rows in this database, normalized with Rust's labels.
async fn turn_rows(pool: &PgPool, agent_id: &str) -> Value {
    let labels = [
        (S, "S"),
        (U1, "U"),
        (W, "W"),
        (RUN, "RUN"),
        (agent_id, "<hex>"),
    ];
    let ctx: (String, String) = sqlx::query_as("SELECT context->>'activeAgentId', context->>'currentTopic' FROM sessions WHERE id = $1::uuid")
        .bind(S)
        .fetch_one(pool)
        .await
        .unwrap();
    json!({
        "agents": normalize(rows(pool, &format!("SELECT * FROM agents WHERE session_id = '{S}'")).await, &labels),
        "agent_events": normalize(rows(pool, &format!("SELECT * FROM agent_events WHERE session_id = '{S}'")).await
            .into_iter().map(|mut r| { r.as_object_mut().unwrap().remove("id"); r }).collect(), &labels),
        "swarm_nodes": normalize(rows(pool, &format!("SELECT * FROM swarm_nodes WHERE root_session_id = '{S}'")).await, &labels),
        "audit_log": normalize(rows(pool, &format!("SELECT * FROM audit_log WHERE session_id = '{S}' AND resource_type = 'agent'")).await
            .into_iter().map(|mut r| { r.as_object_mut().unwrap().remove("id"); r }).collect(), &labels),
        "session_context": {"activeAgentId": if ctx.0 == agent_id { "<hex>" } else { "?" }, "currentTopic": ctx.1},
    })
}

fn expected_turn_rows() -> Value {
    let f = node_rows();
    let owned = node_labels(&f);
    let labels: Vec<(&str, &str)> = owned.iter().map(|(a, b)| (a.as_str(), *b)).collect();
    // Serial / random row ids are not compared (Rust drops them too).
    let strip = |t: &str| -> Vec<Value> {
        f[t].as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(|mut r| {
                if matches!(t, "audit_log" | "agent_events") {
                    r.as_object_mut().unwrap().remove("id");
                }
                r
            })
            .collect()
    };
    json!({
        "agents": normalize(strip("agents"), &labels),
        "agent_events": normalize(strip("agent_events"), &labels),
        "swarm_nodes": normalize(strip("swarm_nodes"), &labels),
        "audit_log": normalize(strip("audit_log"), &labels),
        "session_context": f["session_context"],
    })
}

fn root_budget() -> NodeBudget {
    NodeBudget::root(&LevelDefaults::default())
}

#[tokio::test]
async fn writes_the_node_recorded_turn_rows() {
    let (_pg, pool) = migrated().await;
    let manager = AgentManager::new(4);
    let persist = AgentPersistence::attach(pool.clone(), &manager).unwrap();
    assert!(
        AgentPersistence::attach(pool.clone(), &manager).is_none(),
        "attach is once"
    );
    let store = PgSwarmStore::new(pool.clone());

    // The events Node's worker emitted for this turn, in its order.
    let handle = manager.spawn(turn_options()).unwrap();
    let id = handle.id();
    create_root_node(
        &pool,
        &id,
        S,
        "general",
        "fake-model",
        &root_budget(),
        MESSAGE,
    )
    .await;
    handle.start();
    handle.next_iteration();
    handle.emit(
        AgentEventKind::Thought,
        json!({"model": "fake-model", "messageCount": 3}),
    );
    handle.text_delta(REPLY);
    handle.emit(
        AgentEventKind::Thought,
        json!({"text": REPLY, "truncated": false}),
    );
    handle.add_tokens(125);
    handle.set_billable_tokens(125);
    handle.complete(REPLY);
    finish_root_node(&store, &id, "completed", handle.total_tokens(), None).await;
    persist.flush().await;

    let got = turn_rows(&pool, &id).await;
    let want = expected_turn_rows();
    for table in [
        "agents",
        "agent_events",
        "swarm_nodes",
        "audit_log",
        "session_context",
    ] {
        assert_eq!(got[table], want[table], "{table} differs from Node's rows");
    }
}

/// A model answering from a script, in order.
#[derive(Clone, Default)]
struct Scripted(Arc<Mutex<VecDeque<Completion>>>);

impl ChatModel for Scripted {
    fn complete(
        &self,
        _req: &Request,
    ) -> impl Future<Output = Result<Completion, ClassifiedError>> + Send {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted model call");
        async move { Ok(next) }
    }
}

#[tokio::test]
async fn the_live_loop_writes_the_same_rows_but_its_prompt_shape() {
    let (_pg, pool) = migrated().await;
    let manager = AgentManager::new(4);
    let persist = AgentPersistence::attach(pool.clone(), &manager).unwrap();
    let store = PgSwarmStore::new(pool.clone());
    let model = Scripted(Arc::new(Mutex::new(VecDeque::from([Completion {
        content: REPLY.into(),
        finish_reason: "stop".into(),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 25,
            total_tokens: 125,
            available: true,
            ..Usage::default()
        },
        model: "fake-model".into(),
        tool_calls: Vec::new(),
        request_id: None,
        latency_ms: 1,
        reasoning_content: None,
        provider_raw: None,
    }]))));
    let config = LoopConfig {
        model: "fake-model".into(),
        max_iterations: 10,
        context_window: 128_000,
        max_token_budget: 0,
        tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
        retry_backoff: Duration::from_millis(1),
    };
    let handle = manager.spawn(turn_options()).unwrap();
    let id = handle.id();
    create_root_node(
        &pool,
        &id,
        S,
        "general",
        "fake-model",
        &root_budget(),
        MESSAGE,
    )
    .await;
    let mut agent = Agent::new(model, config, "sys", Vec::new()).with_handle(Arc::clone(&handle));
    handle.start();
    let out = agent.run(MESSAGE).await.unwrap();
    handle.complete(&out.text);
    finish_root_node(&store, &id, "completed", handle.total_tokens(), None).await;
    persist.flush().await;

    let mut got = turn_rows(&pool, &id).await;
    let want = expected_turn_rows();
    // The one difference is the prompt's shape, owned by the root turn's
    // prompt composition (3j-3b-3 `b04ea41d`): Node sends the install tier
    // as its own system message (C3 split), so its first call carries three
    // messages where this bare loop carries two.
    let events = got["agent_events"].as_array_mut().unwrap();
    let call = events
        .iter_mut()
        .find(|e| e["data"].get("messageCount").is_some())
        .unwrap();
    assert_eq!(call["data"]["messageCount"], 2);
    call["data"]["messageCount"] = json!(3);
    let events = normalize(events.clone(), &[]);
    got["agent_events"] = Value::Array(events);
    for table in [
        "agents",
        "agent_events",
        "swarm_nodes",
        "audit_log",
        "session_context",
    ] {
        assert_eq!(got[table], want[table], "{table} differs from Node's rows");
    }
}

#[tokio::test]
async fn stops_zombies_and_cascades_over_swarm_nodes() {
    let (_pg, pool) = migrated().await;
    let manager = AgentManager::new(8);
    let persist = AgentPersistence::attach(pool.clone(), &manager).unwrap();
    let hub = Hub::new(100);
    let pm = PermissionManager::new(pool.clone());
    bridge_permissions(&pm, &hub, Some(&manager));

    // A zombie row (no worker in memory) with a pending request.
    exec(&pool, &format!(
        "INSERT INTO agents (id, session_id, user_id, status) VALUES ('zombie', '{S}', '{U1}', 'running');
         INSERT INTO permission_requests (user_id, agent_id, session_id, skill_id, action, context)
           VALUES ('{U1}', 'zombie', '{S}', 'shell', 'execute', '{{}}');"
    )).await;
    manager.stop("zombie", false, None);
    // One that ended keeps its end.
    exec(&pool, &format!(
        "INSERT INTO agents (id, session_id, user_id, status) VALUES ('ended', '{S}', '{U1}', 'completed');"
    )).await;
    manager.stop("ended", false, None);

    // root → child (in memory) → grandchild (a row only, another process's).
    let root = manager
        .spawn(SpawnOptions {
            session_id: S.into(),
            user_id: U1.into(),
            ..SpawnOptions::default()
        })
        .unwrap();
    let child = manager
        .spawn(SpawnOptions {
            session_id: S.into(),
            user_id: U1.into(),
            parent_agent_id: Some(root.id()),
            ..SpawnOptions::default()
        })
        .unwrap();
    root.start();
    child.start();
    exec(&pool, &format!(
        "INSERT INTO swarm_nodes (id, root_session_id, parent_node_id, depth, kind, role, topic_path, model, token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash) VALUES
         ('{r}', '{S}', NULL, 0, 'root', 'general', 'root', 'm', 1, 1, 1, 'h'),
         ('{c}', '{S}', '{r}', 1, 'agent', 'research', 'root/a', 'm', 1, 1, 1, 'h'),
         ('far', '{S}', '{c}', 2, 'agent', 'research', 'root/a/b', 'm', 1, 1, 1, 'h'),
         ('other', '{S}', NULL, 0, 'root', 'general', 'root', 'm', 1, 1, 1, 'h');",
        r = root.id(), c = child.id()
    )).await;
    manager.stop(&root.id(), true, Some(U1));
    persist.flush().await;
    // The cascade's DB walk runs on the writer; flush again after it queued.
    persist.flush().await;

    let agent = |id: &str| {
        let pool = pool.clone();
        let id = id.to_owned();
        async move {
            sqlx::query_as::<_, (String, Option<String>, bool)>(
                "SELECT status::text, error, completed_at IS NOT NULL FROM agents WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        agent("zombie").await,
        (
            "stopped".into(),
            Some("Stopped manually (not in memory)".into()),
            true
        )
    );
    assert_eq!(agent("ended").await, ("completed".into(), None, false));
    // The stop releases the request in a task of its own, which `flush` does not wait for.
    let mut request = String::new();
    for _ in 0..200 {
        request =
            sqlx::query_scalar("SELECT status FROM permission_requests WHERE agent_id = 'zombie'")
                .fetch_one(&pool)
                .await
                .unwrap();
        if request != "pending" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(request, "expired", "a zombie's pending request is released");
    // In memory: the root stopped by the user, the child by the cascade;
    // the worker's terminal update has no error and no audit row.
    assert_eq!(root.status(), AgentStatus::Stopped);
    assert_eq!(child.status(), AgentStatus::Stopped);
    assert_eq!(agent(&root.id()).await, ("stopped".into(), None, true));
    assert_eq!(agent(&child.id()).await, ("stopped".into(), None, true));
    let reasons: Vec<Value> = manager
        .events(&child.id(), 0)
        .iter()
        .filter(|e| e.event.kind == AgentEventKind::StatusChange)
        .map(|e| e.event.data.clone())
        .collect();
    assert_eq!(
        reasons.last().unwrap()["reason"],
        "cascade_cancelled_from_ancestor"
    );
    let nodes: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT id, status::text, error FROM swarm_nodes ORDER BY depth, id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let by_id: HashMap<_, _> = nodes.into_iter().map(|(i, s, e)| (i, (s, e))).collect();
    let cancelled = (
        "cancelled".to_owned(),
        Some("cascade_cancelled_from_ancestor".to_owned()),
    );
    assert_eq!(by_id[&child.id()], cancelled);
    assert_eq!(by_id["far"], cancelled);
    assert_eq!(
        by_id[&root.id()].0,
        "running",
        "the walk starts below the stopped node"
    );
    assert_eq!(by_id["other"].0, "running");
    let stops: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action::text = 'agent_completed' OR action::text = 'agent_failed'").fetch_one(&pool).await.unwrap();
    assert_eq!(stops, 0, "a stop is not audited");
}

#[tokio::test]
async fn failures_storage_off_and_companion_briefings_write_like_node() {
    let (_pg, pool) = migrated().await;
    let manager = AgentManager::new(8);
    let persist = AgentPersistence::attach(pool.clone(), &manager).unwrap();
    let forwarded: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&forwarded);
    manager.on_event(Arc::new(move |e| {
        sink.lock()
            .unwrap()
            .push(format!("{}:{}", e.agent_id, e.kind.as_str()));
    }));

    let failed = manager
        .spawn(SpawnOptions {
            session_id: S.into(),
            user_id: U1.into(),
            model: "m".into(),
            ..SpawnOptions::default()
        })
        .unwrap();
    failed.start();
    failed.fail("provider down");
    let off = manager
        .spawn(SpawnOptions {
            session_id: S.into(),
            user_id: U1.into(),
            content_storage_off: true,
            ..SpawnOptions::default()
        })
        .unwrap();
    off.start();
    off.complete("x");
    let brief = manager
        .spawn(SpawnOptions {
            session_id: S.into(),
            user_id: U1.into(),
            companion_briefing: true,
            delegation_dispatch_id: Some("d1".into()),
            ..SpawnOptions::default()
        })
        .unwrap();
    brief.start();
    brief.text_delta("hidden");
    brief.complete("y");
    persist.flush().await;

    let row: (String, Option<String>, String) =
        sqlx::query_as("SELECT status::text, error, metadata::text FROM agents WHERE id = $1")
            .bind(failed.id())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (row.0.as_str(), row.1.as_deref()),
        ("failed", Some("provider down"))
    );
    let audit: (String,) = sqlx::query_as("SELECT details::text FROM audit_log WHERE action::text = 'agent_failed' AND resource_id = $1").bind(failed.id()).fetch_one(&pool).await.unwrap();
    let details: Value = serde_json::from_str(&audit.0).unwrap();
    assert_eq!(details["error"], "provider down");
    assert_eq!(details["model"], "m");
    let count = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM agent_events WHERE agent_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        count(failed.id()).await,
        3,
        "running, failed, error: one row each"
    );
    assert_eq!(
        count(off.id()).await,
        0,
        "content storage off: no event rows"
    );
    assert_eq!(
        count(brief.id()).await,
        3,
        "a briefing is persisted (not its streamed text)"
    );
    let meta: (String,) = sqlx::query_as("SELECT metadata::text FROM agents WHERE id = $1")
        .bind(brief.id())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&meta.0).unwrap(),
        json!({"root": false, "companionBriefing": true, "delegationDispatchId": "d1"})
    );
    let seen = forwarded.lock().unwrap().clone();
    assert!(
        seen.iter().all(|e| !e.starts_with(&brief.id())),
        "briefing events are never forwarded: {seen:?}"
    );
    assert!(
        seen.iter().any(|e| e.starts_with(&off.id())),
        "storage-off events are still forwarded"
    );
}

#[tokio::test]
async fn stop_all_rechecks_admission_and_the_reapers_view() {
    let manager = AgentManager::new(8);
    let a = manager
        .spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "system".into(),
            execution_environment_id: Some("env1".into()),
            ..SpawnOptions::default()
        })
        .unwrap();
    let b = manager
        .spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "system".into(),
            ..SpawnOptions::default()
        })
        .unwrap();
    let c = manager
        .spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "system".into(),
            execution_environment_id: Some("env2".into()),
            ..SpawnOptions::default()
        })
        .unwrap();
    for h in [&a, &b, &c] {
        h.start();
    }
    // env1 edited, env2 unchanged; the legacy agent matches nothing new.
    let previous = [
        json!({"id": "env1", "enabled": true, "roots": ["/a"]}),
        json!({"id": "env2", "enabled": true}),
    ];
    let current = [
        json!({"id": "env1", "enabled": true, "roots": ["/b"]}),
        json!({"id": "env2", "enabled": true}),
    ];
    assert_eq!(
        manager.recheck_environments(&current, &previous, |_| false),
        1
    );
    assert_eq!(a.status(), AgentStatus::Stopped);
    assert_eq!(c.status(), AgentStatus::Running);
    // A disabled environment and a newly matching legacy agent stop.
    let disabled = [
        json!({"id": "env1", "enabled": true, "roots": ["/b"]}),
        json!({"id": "env2", "enabled": false}),
    ];
    assert_eq!(
        manager.recheck_environments(&disabled, &current, |ctx| ctx.id == b.id()),
        2
    );

    // The reaper sees an in-memory worker as alive, and blocked while waiting.
    let d = manager
        .spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "system".into(),
            ..SpawnOptions::default()
        })
        .unwrap();
    d.start();
    assert!(
        Workers::activity(&manager, &d.id())
            .unwrap()
            .blocked_since
            .is_none()
    );
    d.set_blocked(true);
    assert!(
        Workers::activity(&manager, &d.id())
            .unwrap()
            .blocked_since
            .is_some()
    );
    assert!(Workers::activity(&manager, "gone").is_none());
    let e = manager
        .spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "system".into(),
            ..SpawnOptions::default()
        })
        .unwrap();
    e.start();
    let r = manager.stop_all(Duration::from_millis(200), true).await;
    assert_eq!((r.stopped, r.still_running), (2, 0));
    assert_eq!(d.status(), AgentStatus::Stopped);
    Workers::stop(&manager, &e.id());

    // Admission: a real user is checked, a system job is not.
    struct Gate;
    impl SpawnAdmission for Gate {
        fn concurrent_agents<'a>(&'a self, user_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                if user_id == U2 {
                    Err("Quota exceeded: concurrentAgents".into())
                } else {
                    Ok(())
                }
            })
        }
        fn spend<'a>(&'a self, opts: &'a SpawnOptions) -> BoxFuture<'a, Result<(), SpendCheck>> {
            Box::pin(async move {
                match opts.role.as_str() {
                    "paused" => Err(SpendCheck::Exceeded("Spend budget paused".into())),
                    "db-down" => Err(SpendCheck::Unavailable("relation does not exist".into())),
                    _ => Ok(()),
                }
            })
        }
    }
    let m = AgentManager::new(8);
    let opts = |user: &str, role: &str| SpawnOptions {
        session_id: "s".into(),
        user_id: user.into(),
        role: role.into(),
        ..SpawnOptions::default()
    };
    assert_eq!(
        m.spawn_admitted(opts(U2, ""), &Gate).await.unwrap_err(),
        SpawnRefused::Quota("Quota exceeded: concurrentAgents".into())
    );
    assert_eq!(
        m.spawn_admitted(opts(U1, "paused"), &Gate)
            .await
            .unwrap_err(),
        SpawnRefused::SpendBudget("Spend budget paused".into())
    );
    assert!(
        m.spawn_admitted(opts(U1, "db-down"), &Gate).await.is_ok(),
        "an unavailable spend check does not block"
    );
    assert!(
        m.spawn_admitted(opts("system", "paused"), &Gate)
            .await
            .is_ok(),
        "system jobs skip the per-user checks"
    );
    assert_eq!(m.list().len(), 2);
}

#[tokio::test]
async fn swarm_events_and_narration_reach_the_hub() {
    let (_pg, pool) = migrated().await;
    let hub = Hub::new(100);
    let seen: Arc<Mutex<Vec<GatewayEvent>>> = Arc::default();
    let sink = Arc::clone(&seen);
    hub.bus().subscribe(
        "*",
        Arc::new(move |e: &GatewayEvent| sink.lock().unwrap().push(e.clone())),
    );

    // The octipus preset's templates (personas/octipus.yaml).
    let yaml = std::fs::read_to_string(repo_root().join("personas/octipus.yaml")).unwrap();
    let spawn = "Octipus dispatches a {{role}} arm. {{verb}}.";
    let ok = "{{role}} arm returned. {{summary_one_liner}}";
    assert!(
        yaml.contains(spawn) && yaml.contains(ok),
        "personas/octipus.yaml changed"
    );
    let templates = HashMap::from([
        ("spawn_single".to_owned(), spawn.to_owned()),
        ("completion_ok".to_owned(), ok.to_owned()),
    ]);
    let source: Arc<dyn NarrationSource> = Arc::new(PgNarrationSource {
        pool: pool.clone(),
        presets: HashMap::from([(
            "octipus".to_owned(),
            ("Octipus".to_owned(), "minimal".to_owned(), templates),
        )]),
    });
    install_narration_bridge(&hub, &source);

    let events = HubSwarmEvents(Arc::downgrade(&hub));
    for (kind, payload) in [
        (
            "swarm.node_spawned",
            json!({"role": "general", "taskBriefPreview": MESSAGE}),
        ),
        (
            "swarm.node_completed",
            json!({"role": "general", "status": "completed"}),
        ),
    ] {
        events.publish(SwarmEvent {
            kind,
            source: "swarm:abc".into(),
            user_id: Some(U1.into()),
            session_id: S.into(),
            payload,
        });
    }
    // An unknown session has no owner: no narration.
    events.publish(SwarmEvent {
        kind: "swarm.node_spawned",
        source: "swarm:abc".into(),
        user_id: None,
        session_id: U2.into(),
        payload: json!({}),
    });
    for _ in 0..200 {
        if seen
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind() == "swarm.narration")
            .count()
            >= 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let all = seen.lock().unwrap().clone();
    let narrations: Vec<&GatewayEvent> = all
        .iter()
        .filter(|e| e.kind() == "swarm.narration")
        .collect();
    // The texts and shapes of the fixture Node recorded for this turn.
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(manifest().join("tests/fixtures/root-turn-node.json")).unwrap(),
    )
    .unwrap();
    let node_texts: Vec<&str> = recorded["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "swarm.narration")
        .map(|e| e["payload"]["text"].as_str().unwrap())
        .collect();
    let texts: Vec<&str> = narrations
        .iter()
        .map(|e| e.event.payload["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, node_texts);
    let spawned = all
        .iter()
        .find(|e| e.kind() == "swarm.node_spawned")
        .unwrap();
    assert_eq!(
        narrations[0].event.payload["sourceEventId"],
        json!(spawned.id)
    );
    assert_eq!(
        narrations[0].event.payload["sourceEventType"],
        "swarm.node_spawned"
    );
    assert_eq!(
        (
            narrations[0].event.source.as_str(),
            narrations[0].event.user_id.as_deref(),
            narrations[0].event.session_id.as_deref()
        ),
        ("swarm:abc", Some(U1), Some(S))
    );
    // narration: off in the owner's profile silences it.
    exec(&pool, &format!("INSERT INTO profiles (user_id, category, name, facts) VALUES ('{U1}', 'assistant', 'Octi', '[{{\"key\":\"narration\",\"value\":\"off\"}}]')")).await;
    let before = narrations.len();
    events.publish(SwarmEvent {
        kind: "swarm.node_spawned",
        source: "swarm:abc".into(),
        user_id: Some(U1.into()),
        session_id: S.into(),
        payload: json!({"role": "research"}),
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|e| e.kind() == "swarm.narration")
            .count(),
        before
    );
}

// ── Against Node's saved answers ─────────────────────────────────────

/// A previous process's crash: agent rows left running, a pending and an
/// answered request, old and fresh events, a root with an in-flight child
/// in the ledger (no terminal), an old zombie node, and a detached child of
/// a finished parent nobody collected.
async fn seed_crash(pool: &PgPool) {
    exec(pool, &format!(
        "INSERT INTO agents (id, session_id, user_id, status) VALUES
           ('a-run', '{S}', '{U1}', 'running'), ('a-done', '{S}', '{U1}', 'completed');
         INSERT INTO agent_events (agent_id, session_id, user_id, type, data, created_at) VALUES
           ('a-done', '{S}', '{U1}', 'complete', '{{}}', now() - interval '2 days'),
           ('a-run', '{S}', '{U1}', 'thought', '{{}}', now());
         INSERT INTO permission_requests (id, user_id, agent_id, session_id, skill_id, action, context, status) VALUES
           ('00000000-0000-4000-8000-0000000000e1', '{U1}', 'a-run', '{S}', 'shell', 'execute', '{{}}', 'pending'),
           ('00000000-0000-4000-8000-0000000000e2', '{U1}', 'a-done', '{S}', 'shell', 'execute', '{{}}', 'approved');
         INSERT INTO swarm_nodes (id, root_session_id, parent_node_id, depth, kind, role, topic_path, model, token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash, spawn_mode, status, created_at) VALUES
           ('root', '{S}', NULL, 0, 'root', 'general', 'root', 'm', 1, 1, 1, 'h', 'await', 'completed', now() - interval '2 hours'),
           ('lost', '{S}', 'root', 1, 'agent', 'research', 'root/a', 'm', 1, 1, 1, 'h', 'await', 'running', now()),
           ('zombie', '{S}', 'root', 1, 'agent', 'research', 'root/b', 'm', 1, 1, 1, 'h', 'await', 'running', now() - interval '1 hour'),
           ('forgot', '{S}', 'root', 1, 'subagent', 'research', 'root/c', 'm', 1, 1, 1, 'h', 'detach', 'running', now()),
           ('lost-old', '{S}', 'root', 1, 'agent', 'research', 'root/d', 'm', 1, 1, 1, 'h', 'await', 'running', now() - interval '1 hour');
         INSERT INTO run_events (run_id, subject, subject_id, parent_subject_id, event, payload) VALUES
           ('{S}', 'swarm_node', 'lost', 'root', 'spawn', '{{\"topicPath\":\"root/a\",\"role\":\"research\",\"depth\":1}}'),
           ('{S}', 'swarm_node', 'lost-old', 'root', 'spawn', '{{\"topicPath\":\"root/d\",\"role\":\"research\",\"depth\":1}}');
         UPDATE run_events SET created_at = now() - interval '1 hour' WHERE subject_id = 'lost-old';"
    )).await;
}

async fn boot_tables(pool: &PgPool) -> Value {
    json!({
        "agents": normalize(rows(pool, "SELECT id, status, error, completed_at FROM agents").await, &[]),
        "agent_events": normalize(rows(pool, "SELECT agent_id, type FROM agent_events").await, &[]),
        "permission_requests": normalize(rows(pool, "SELECT id, status FROM permission_requests").await, &[]),
        "swarm_nodes": normalize(rows(pool, "SELECT id, status, error, completed_at FROM swarm_nodes").await, &[]),
        "run_events": normalize(rows(pool, "SELECT subject_id, parent_subject_id, event, payload FROM run_events").await, &[]),
    })
}

const OLDER_THAN: Duration = Duration::from_mins(10);

fn permission_request(agent: &str) -> ApprovalRequest {
    ApprovalRequest {
        user_id: U1.into(),
        agent_id: agent.into(),
        tool_id: "shell".into(),
        action: "execute".into(),
        session_id: Some(S.into()),
        args: json!({"command": "pwd"}),
        ..ApprovalRequest::default()
    }
}

#[tokio::test]
async fn spawn_admission_short_circuits_quota_and_preserves_capacity() {
    struct Admission {
        calls: Mutex<Vec<&'static str>>,
        reject_quota: bool,
    }
    impl SpawnAdmission for Admission {
        fn concurrent_agents<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("quota");
                if self.reject_quota {
                    Err("quota".into())
                } else {
                    Ok(())
                }
            })
        }
        fn spend<'a>(&'a self, _: &'a SpawnOptions) -> BoxFuture<'a, Result<(), SpendCheck>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("spend");
                Ok(())
            })
        }
    }
    let manager = AgentManager::new(1);
    let denied = Admission {
        calls: Mutex::default(),
        reject_quota: true,
    };
    assert_eq!(
        manager
            .spawn_admitted(turn_options(), &denied)
            .await
            .unwrap_err(),
        SpawnRefused::Quota("quota".into())
    );
    assert_eq!(*denied.calls.lock().unwrap(), ["quota"]);
    assert!(manager.list().is_empty());
    let allowed = Admission {
        calls: Mutex::default(),
        reject_quota: false,
    };
    let first = manager
        .spawn_admitted(turn_options(), &allowed)
        .await
        .unwrap();
    assert_eq!(*allowed.calls.lock().unwrap(), ["quota", "spend"]);
    // A created worker occupies the last slot even before it starts running.
    assert!(matches!(
        manager.spawn_admitted(turn_options(), &allowed).await,
        Err(SpawnRefused::Concurrency(_))
    ));
    assert_eq!(manager.list().len(), 1);
    first.stop("release slot");
    let replacement = manager
        .spawn_admitted(turn_options(), &allowed)
        .await
        .unwrap();
    replacement.stop("done");
    assert_eq!(manager.running_count(), 0);
}

#[tokio::test]
async fn permission_waits_keep_agent_blocked_until_last_scoped_resolution() {
    let (_pg, pool) = migrated().await;
    let manager = AgentManager::new(4);
    let agent = manager.spawn(turn_options()).unwrap();
    agent.start();
    let pm = PermissionManager::new(pool.clone());
    bridge_permissions(&pm, &Hub::new(100), Some(&manager));
    let states = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&states);
    pm.on_wait_state_change(Arc::new(move |_, waiting, _| {
        sink.lock().unwrap().push(waiting);
    }));
    let first = pm
        .request_approval(permission_request(&agent.id()))
        .await
        .unwrap();
    let second = pm
        .request_approval(permission_request(&agent.id()))
        .await
        .unwrap();
    let foreign = pm
        .request_approval(ApprovalRequest {
            user_id: U2.into(),
            ..permission_request("foreign")
        })
        .await
        .unwrap();
    assert!(
        Workers::activity(&manager, &agent.id())
            .unwrap()
            .blocked_since
            .is_some()
    );
    assert!(!pm.approve(&first, U2, None).await.unwrap());
    assert!(pm.approve(&first, U1, Some("allowed")).await.unwrap());
    assert_eq!(
        pm.wait_for_approval(&first, Some(&agent.id()), None, None)
            .await,
        (true, Some("allowed".into()))
    );
    assert!(
        Workers::activity(&manager, &agent.id())
            .unwrap()
            .blocked_since
            .is_some()
    );
    assert_eq!(
        pm.expire_for_user_in_session(U1, "not-a-session")
            .await
            .unwrap(),
        0
    );
    assert_eq!(pm.expire_for_user_in_session(U1, S).await.unwrap(), 1);
    assert_eq!(
        pm.wait_for_approval(&second, Some(&agent.id()), None, None)
            .await,
        (false, None)
    );
    assert!(
        Workers::activity(&manager, &agent.id())
            .unwrap()
            .blocked_since
            .is_none()
    );
    assert_eq!(pm.pending_requests(U2).await.unwrap()[0].id, foreign);
    assert_eq!(pm.expire_for_user(U2).await.unwrap(), 1);
    assert_eq!(
        pm.wait_for_approval(&foreign, Some("foreign"), None, None)
            .await,
        (false, None)
    );
    assert_eq!(*states.lock().unwrap(), [true, true, false, false]);
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
    agent.complete("done");
}

/// `ApprovalNeedsAnswersError`: an approved CLI question without every
/// answer stays pending (for the requester and an admin alike); a deny needs
/// none, a foreign approver sees the miss, and full answers settle it.
#[tokio::test]
async fn cli_question_approval_needs_its_answers() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let question = |agent: &str| ApprovalRequest {
        tool_id: "cli-native:AskUserQuestion".into(),
        action: "ask".into(),
        args: json!({"questions": [{"question": "Which?", "options": [{"label": "A"}]}]}),
        ..permission_request(agent)
    };
    let id = pm.request_approval(question("q1")).await.unwrap();
    for resolution in [None, Some(""), Some("{}"), Some(r#"{"Which?":"  "}"#)] {
        assert!(matches!(
            pm.approve(&id, U1, resolution).await,
            Err(SettleError::NeedsAnswers(_))
        ));
    }
    assert!(matches!(
        pm.resolve_as_admin(&id, true, U2, "admin").await,
        Err(SettleError::NeedsAnswers(_))
    ));
    // Someone else's request is a miss, not a 400: ids cannot be probed.
    assert!(!pm.approve(&id, U2, None).await.unwrap());
    assert_eq!(pm.pending_requests(U1).await.unwrap().len(), 1);
    assert!(
        pm.approve(&id, U1, Some(r#"{"Which?":"A"}"#))
            .await
            .unwrap()
    );
    assert!(
        !pm.approve(&id, U1, Some(r#"{"Which?":"A"}"#))
            .await
            .unwrap()
    );
    let denied = pm.request_approval(question("q2")).await.unwrap();
    assert!(pm.deny(&denied, U1, None).await.unwrap());
}

/// A question whose call is dropped (a cancelled run) expires and is told so
/// once; one that another process answered is told once too.
#[tokio::test]
async fn a_dropped_or_elsewhere_answered_question_is_told_once() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let (told, mut ended) = tokio::sync::mpsc::unbounded_channel();
    pm.on_resolved(Arc::new(move |r| {
        let _ = told.send((r.request_id.clone(), r.status));
    }));
    let waiting = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&waiting);
    let watch = pm.watch_waits("a1", move |w| log.lock().unwrap().push(w.waiting));

    let dropped = pm.request_approval(permission_request("a1")).await.unwrap();
    {
        let wait = pm.wait_for_approval(&dropped, Some("a1"), None, None);
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
    }
    assert_eq!(ended.recv().await.unwrap(), (dropped.clone(), "expired"));
    assert!(!pm.approve(&dropped, U1, None).await.unwrap());

    let elsewhere = pm.request_approval(permission_request("a1")).await.unwrap();
    let other = PermissionManager::new(pool.clone());
    assert!(other.approve(&elsewhere, U1, Some("yes")).await.unwrap());
    assert_eq!(
        pm.wait_for_approval(&elsewhere, Some("a1"), None, None)
            .await,
        (true, Some("yes".into()))
    );
    assert_eq!(ended.recv().await.unwrap(), (elsewhere, "approved"));
    assert_eq!(*waiting.lock().unwrap(), [true, false, true, false]);
    drop(watch);
    let last = pm.request_approval(permission_request("a1")).await.unwrap();
    assert!(pm.deny(&last, U1, None).await.unwrap());
    assert_eq!(ended.recv().await.unwrap(), (last, "denied"));
    assert!(ended.try_recv().is_err());
    assert_eq!(waiting.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn permission_cancel_timeout_invalid_ids_and_expiry_fail_closed() {
    use tokio_util::sync::CancellationToken;

    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        pm.request_approval(ApprovalRequest {
            cancel: Some(cancelled.clone()),
            ..permission_request("stopped")
        })
        .await
        .is_err()
    );
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
    for (agent, cancel, timeout) in [
        ("cancel", Some(&cancelled), None),
        ("timeout", None, Some(Duration::from_millis(1))),
    ] {
        let id = pm
            .request_approval(permission_request(agent))
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(5),
                pm.wait_for_approval(&id, Some(agent), cancel, timeout)
            )
            .await
            .unwrap(),
            (false, None)
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM permission_requests WHERE id::text = $1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "expired");
        assert!(!pm.approve(&id, U1, None).await.unwrap());
    }
    for id in ["", "not-a-uuid", "' OR true --", U2] {
        assert_eq!(
            pm.respond_view(id, U1, true, None).await.unwrap(),
            json!({"error": "Permission request not found or already resolved"})
        );
    }
    let id = pm
        .request_approval(permission_request("expired-deadline"))
        .await
        .unwrap();
    sqlx::query("UPDATE permission_requests SET expires_at = now() - interval '1 second' WHERE id::text = $1")
        .bind(&id).execute(&pool).await.unwrap();
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
    assert!(!pm.approve(&id, U1, None).await.unwrap());
    assert!(pm.deny(&id, U1, Some("expired")).await.unwrap());
    assert_eq!(
        pm.wait_for_approval(&id, Some("expired-deadline"), None, None)
            .await,
        (false, Some("expired".into()))
    );
}

#[tokio::test]
async fn permission_admin_respects_shared_workspace_and_expiry_scope() {
    let (_pg, pool) = migrated().await;
    const SHARED: &str = "00000000-0000-4000-8000-0000000000b2";
    const SHARED_SESSION: &str = "00000000-0000-4000-8000-0000000000c2";
    exec(&pool, &format!(
        "INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{SHARED}', NULL, 'shared', 'Shared', 'shared', '/w/shared');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, workspace_id) VALUES ('{SHARED_SESSION}', '{U1}', 'webchat', 'shared', '{SHARED}');"
    )).await;
    let pm = PermissionManager::new(pool.clone());
    let personal = pm
        .request_approval(permission_request("personal"))
        .await
        .unwrap();
    let stamped = pm
        .request_approval(ApprovalRequest {
            workspace_id: Some(SHARED.into()),
            ..permission_request("stamped")
        })
        .await
        .unwrap();
    let inherited = pm
        .request_approval(ApprovalRequest {
            session_id: Some(SHARED_SESSION.into()),
            ..permission_request("inherited")
        })
        .await
        .unwrap();
    assert!(
        pm.resolve_as_admin(&personal, true, U2, "admin")
            .await
            .unwrap()
    );
    for id in [&stamped, &inherited] {
        assert!(!pm.resolve_as_admin(id, true, U2, "admin").await.unwrap());
        assert!(!pm.resolve_as_admin(id, false, U2, "admin").await.unwrap());
    }
    assert_eq!(
        pm.expire_for_user_in_workspace(U2, SHARED).await.unwrap(),
        0
    );
    assert_eq!(
        pm.expire_for_user_in_workspace(U1, SHARED).await.unwrap(),
        2
    );
    assert_eq!(
        pm.expire_for_user_in_workspace(U1, SHARED).await.unwrap(),
        0
    );
    for (id, agent) in [(&stamped, "stamped"), (&inherited, "inherited")] {
        assert_eq!(
            pm.wait_for_approval(id, Some(agent), None, None).await,
            (false, None)
        );
    }
    assert_eq!(
        pm.wait_for_approval(&personal, Some("personal"), None, None)
            .await,
        (true, Some("admin".into()))
    );
}

#[tokio::test]
async fn permission_cancel_during_creation_expires_row_without_notifying_clients() {
    use tokio_util::sync::CancellationToken;

    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let cancel = CancellationToken::new();
    let on_wait = cancel.clone();
    pm.on_wait_state_change(Arc::new(move |_, waiting, _| {
        if waiting {
            on_wait.cancel();
        }
    }));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&requests);
    pm.on_request(Arc::new(move |r| sink.lock().unwrap().push(r.clone())));
    assert!(
        pm.request_approval(ApprovalRequest {
            cancel: Some(cancel),
            ..permission_request("cancel-during-create")
        })
        .await
        .is_err()
    );
    assert!(requests.lock().unwrap().is_empty());
    let statuses: Vec<String> = sqlx::query_scalar("SELECT status FROM permission_requests")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        statuses,
        ["expired"],
        "stopped request must not remain answerable"
    );
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
}

/// Polls `sql` until it says true: what the pool's connections are at. On a
/// connection of its own, so that it does not show up in the answer.
async fn until(pool: &PgPool, sql: &'static str) {
    use sqlx::Connection as _;
    let mut own = sqlx::PgConnection::connect_with(&pool.connect_options())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !sqlx::query_scalar::<_, bool>(sql)
            .fetch_one(&mut own)
            .await
            .unwrap()
        {}
    })
    .await
    .expect(sql);
}

/// The agent is stopped while the row of its question is being written: the
/// stop finds no row yet, and the question ends all the same.
#[tokio::test]
async fn a_stop_during_the_creation_of_a_question_leaves_none_open() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let requests = Arc::new(Mutex::new(0));
    let heard = Arc::clone(&requests);
    pm.on_request(Arc::new(move |_| *heard.lock().unwrap() += 1));
    // Holds the insert at its foreign key, and nothing else.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id::text = $1 FOR UPDATE")
        .bind(U1)
        .execute(&mut *hold)
        .await
        .unwrap();
    let asking = tokio::spawn({
        let pm = Arc::clone(&pm);
        async move { pm.request_approval(permission_request("a1")).await }
    });
    until(&pool, "SELECT count(*) > 0 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'").await;
    pm.cancel_waits("a1");
    // The stop has looked for the agent's open rows.
    until(&pool, "SELECT count(*) > 0 FROM pg_stat_activity WHERE datname = current_database() AND state = 'idle' AND query LIKE 'UPDATE permission_requests%'").await;
    hold.commit().await.unwrap();
    assert_eq!(
        asking.await.unwrap(),
        Err(octipus_agent::permissions::ApprovalError::StoppedWhileCreating)
    );
    assert_eq!(*requests.lock().unwrap(), 0);
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
}

/// The call is dropped while the row is being written: the database stores it
/// all the same, and it expires.
#[tokio::test]
async fn a_question_dropped_during_its_creation_expires() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM users WHERE id::text = $1 FOR UPDATE")
        .bind(U1)
        .execute(&mut *hold)
        .await
        .unwrap();
    let asking = tokio::spawn({
        let pm = Arc::clone(&pm);
        async move { pm.request_approval(permission_request("a1")).await }
    });
    until(&pool, "SELECT count(*) > 0 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'").await;
    asking.abort();
    assert!(asking.await.unwrap_err().is_cancelled());
    // Time for a clean-up that does not wait for the row to miss it.
    for _ in 0..50 {
        sqlx::query("SELECT 1").execute(&pool).await.unwrap();
    }
    hold.commit().await.unwrap();
    until(
        &pool,
        "SELECT count(*) = 1 FROM permission_requests WHERE status::text = 'expired'",
    )
    .await;
}

/// An agent that is stopped asks nothing more, although its tool passes no
/// stop signal.
#[tokio::test]
async fn a_stopped_agent_asks_nothing() {
    let (_pg, pool) = migrated().await;
    let manager = AgentManager::new(4);
    let agent = manager.spawn(turn_options()).unwrap();
    agent.start();
    let pm = PermissionManager::new(pool.clone());
    bridge_permissions(&pm, &Hub::new(100), Some(&manager));
    let id = pm
        .request_approval(permission_request(&agent.id()))
        .await
        .unwrap();
    let agent_id = agent.id();
    let wait = pm.wait_for_approval(&id, Some(&agent_id), None, None);
    agent.stop("enough");
    assert_eq!(wait.await, (false, None));
    assert!(
        pm.request_approval(permission_request(&agent.id()))
            .await
            .is_err()
    );
}

/// The clients hear of a question as soon as it can be answered, so its end
/// cannot come first, however long the audit takes.
#[tokio::test]
async fn a_question_is_told_before_its_answer() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let (tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let ends = tx.clone();
    pm.on_request(Arc::new(move |r| {
        let _ = tx.send((r.request_id.clone(), "asked"));
    }));
    pm.on_resolved(Arc::new(move |r| {
        let _ = ends.send((r.request_id.clone(), r.status));
    }));
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE audit_log IN EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let asking = tokio::spawn({
        let pm = Arc::clone(&pm);
        async move { pm.request_approval(permission_request("a1")).await }
    });
    until(&pool, "SELECT count(*) > 0 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'").await;
    let id = pm.pending_requests(U1).await.unwrap()[0].id.clone();
    let answering = tokio::spawn({
        let (pm, id) = (Arc::clone(&pm), id.clone());
        async move { pm.approve(&id, U1, None).await }
    });
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(20), heard.recv())
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(next().await, (id.clone(), "asked"));
    assert_eq!(next().await, (id.clone(), "approved"));
    hold.commit().await.unwrap();
    assert_eq!(asking.await.unwrap(), Ok(id.clone()));
    assert!(answering.await.unwrap().unwrap());
    assert_eq!(
        pm.wait_for_approval(&id, Some("a1"), None, None).await,
        (true, None)
    );
}

/// A purge of its space takes the row away: the clients hear that the
/// question is over.
#[tokio::test]
async fn a_question_whose_row_is_deleted_is_told_as_expired() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let told = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&told);
    pm.on_resolved(Arc::new(move |r| {
        log.lock()
            .unwrap()
            .push((r.request_id.clone(), r.user_id.clone(), r.status));
    }));
    let id = pm.request_approval(permission_request("a1")).await.unwrap();
    sqlx::query("DELETE FROM permission_requests")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        pm.wait_for_approval(&id, Some("a1"), None, None).await,
        (false, None)
    );
    assert_eq!(*told.lock().unwrap(), [(id, U1.to_owned(), "expired")]);
}

/// A wait that ends while its start is still being told: the last state the
/// listeners hear is the true one.
#[tokio::test]
async fn the_last_wait_state_heard_is_the_true_one() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let heard = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&heard);
    let inner = Arc::downgrade(&pm);
    pm.on_wait_state_change(Arc::new(move |agent, waiting, _| {
        if waiting {
            let (pm, agent) = (inner.upgrade().unwrap(), agent.to_owned());
            std::thread::spawn(move || pm.cancel_waits(&agent))
                .join()
                .unwrap();
        }
        log.lock().unwrap().push(waiting);
    }));
    let id = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        pm.wait_for_approval(&id, Some("a1"), None, None).await,
        (false, None)
    );
    assert_eq!(*heard.lock().unwrap(), [true, false]);
}

/// A measured batch, with no machine-speed threshold: semantic assertions
/// stay deterministic while the duration can be compared on the same host.
#[tokio::test]
async fn permission_batch_benchmark_and_competing_answers_settle_once() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let started = std::time::Instant::now();
    for _ in 0..16 {
        let id = pm
            .request_approval(permission_request("batch"))
            .await
            .unwrap();
        let (approve, deny) = tokio::join!(
            pm.approve(&id, U1, Some("yes")),
            pm.deny(&id, U1, Some("no"))
        );
        let (approve, deny) = (approve.unwrap(), deny.unwrap());
        assert_ne!(approve, deny, "exactly one durable answer wins");
        assert_eq!(
            pm.wait_for_approval(&id, Some("batch"), None, None).await,
            (approve, Some(if approve { "yes" } else { "no" }.into()))
        );
    }
    println!(
        "permission batch: 16 request/racing-resolve/wait flows in {:?}",
        started.elapsed()
    );
    let resolutions: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action::text IN ('permission_granted', 'permission_denied')")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(resolutions, 16);
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
}

#[tokio::test]
async fn boot_reconciles_a_crashed_ledger_like_node() {
    // What Node's boot returned and left behind.
    let path = manifest().join("tests/fixtures/agent-persist-boot.json");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let node = &saved["node"];
    let (_pg, pool) = migrated().await;
    seed_crash(&pool).await;
    let manager = AgentManager::new(4);
    let pm = PermissionManager::new(pool.clone());
    let (task, report) = boot(
        &pool,
        &manager,
        Some(&pm),
        || async { (OLDER_THAN, None) },
        Duration::from_hours(1),
    )
    .await;
    task.abort();
    let rust_tables = boot_tables(&pool).await;

    assert_eq!(
        json!({"released": report.released_permission_requests, "stale": report.stale_agents, "deleted": report.deleted_events,
               "resumed": {"roots": report.resumed.0, "reconciled": report.resumed.1}}),
        json!({"released": node["released"], "stale": node["stale"], "deleted": node["deleted"], "resumed": node["resumed"]})
    );
    assert_eq!(
        (node["reaped"].clone(), node["uncollectedDetached"].clone()),
        (json!(2), json!(1))
    );
    for table in [
        "agents",
        "agent_events",
        "permission_requests",
        "swarm_nodes",
        "run_events",
    ] {
        assert_eq!(
            rust_tables[table], saved["tables"][table],
            "{table}: Rust boot differs from Node's"
        );
    }
}

/// Request ids by first appearance; Node's `undefined` fields dropped.
fn canon_permission(v: &Value, ids: &mut Vec<String>) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k.clone(), canon_permission(x, ids)))
                .collect::<Map<_, _>>(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| canon_permission(x, ids)).collect()),
        Value::String(s)
            if uuid::Uuid::try_parse(s).is_ok() && ![U1, U2, S].contains(&s.as_str()) =>
        {
            if !ids.contains(s) {
                ids.push(s.clone());
            }
            json!(format!(
                "<req:{}>",
                ids.iter().position(|i| i == s).unwrap() + 1
            ))
        }
        other => other.clone(),
    }
}

async fn permission_tables(pool: &PgPool) -> Vec<Value> {
    rows(pool, "SELECT id::text, agent_id, skill_id, action, context, status, resolved_by, resolution, resolved_at IS NOT NULL AS resolved FROM permission_requests ORDER BY created_at, id").await
        .into_iter()
        .chain(rows(pool, "SELECT action::text, resource_type, resource_id, session_id, details FROM audit_log WHERE resource_type = 'permission' ORDER BY created_at, action").await)
        .collect()
}

/// The name of the workspace is worth a short wait, not the request: with
/// `workspaces` locked, or unreadable, it goes out without. The lock is held
/// until the request has arrived, however long that takes.
#[tokio::test]
async fn a_permission_request_does_not_wait_for_the_name_of_its_workspace() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let named: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = Arc::clone(&named);
    pm.on_request(Arc::new(move |r| {
        seen.lock()
            .unwrap()
            .push(r.workspace.as_ref().map(|w| w.name.clone()));
    }));
    let ask = async || {
        let request = ApprovalRequest {
            user_id: U1.into(),
            agent_id: "agent-a".into(),
            tool_id: "shell".into(),
            action: "execute".into(),
            session_id: Some(S.into()),
            ..ApprovalRequest::default()
        };
        pm.request_approval(request).await.unwrap();
        named.lock().unwrap().pop().unwrap()
    };
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE workspaces IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    assert_eq!(ask().await, None);
    lock.rollback().await.unwrap();
    assert_eq!(ask().await.as_deref(), Some("A"));
    exec(&pool, "ALTER TABLE workspaces RENAME COLUMN name TO gone").await;
    assert_eq!(ask().await, None);
}

#[tokio::test]
async fn permission_round_trip_matches_node() {
    let want = saved::saved("permissions", "round trip");
    let flow = want["rows"][0]["context"]["flowConsent"].clone();

    let (_pg, pool) = migrated().await;
    let hub = Hub::new(100);
    let manager = AgentManager::new(4);
    let pm = PermissionManager::new(pool.clone());
    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (e1, e2, e3) = (
        Arc::clone(&events),
        Arc::clone(&events),
        Arc::clone(&events),
    );
    pm.on_request(Arc::new(move |r| e1.lock().unwrap().push(json!({"on": "request", "requestId": r.request_id, "userId": r.user_id, "agentId": r.agent_id, "toolId": r.tool_id, "action": r.action, "toolName": r.tool_name, "args": r.args, "sessionId": r.session_id}))));
    pm.on_resolved(Arc::new(move |r| e2.lock().unwrap().push(json!({"on": "resolved", "requestId": r.request_id, "userId": r.user_id, "agentId": r.agent_id, "sessionId": r.session_id, "status": r.status}))));
    pm.on_wait_state_change(Arc::new(move |agent, waiting, req| {
        e3.lock()
            .unwrap()
            .push(json!({"on": "wait", "agentId": agent, "waiting": waiting, "requestId": req}));
    }));
    bridge_permissions(&pm, &hub, Some(&manager));
    let published: Arc<Mutex<Vec<GatewayEvent>>> = Arc::default();
    let sink = Arc::clone(&published);
    hub.bus().subscribe(
        "permission.*",
        Arc::new(move |e: &GatewayEvent| sink.lock().unwrap().push(e.clone())),
    );

    let ask =
        |agent: &str, tool: &str, action: &str, args: Value, name: Option<&str>| ApprovalRequest {
            user_id: U1.into(),
            agent_id: agent.into(),
            tool_id: tool.into(),
            action: action.into(),
            args,
            session_id: Some(S.into()),
            tool_name: name.map(str::to_owned),
            flow_consent: flow.clone(),
            ..ApprovalRequest::default()
        };
    let mut answers = Vec::new();
    let pm2 = Arc::clone(&pm);
    let r1 = pm
        .request_approval(ask(
            "agent-a",
            "shell",
            "execute",
            json!({"command": "ls"}),
            Some("run_command"),
        ))
        .await
        .unwrap();
    let w1 = tokio::spawn({
        let pm = Arc::clone(&pm2);
        let r = r1.clone();
        async move { pm.wait_for_approval(&r, Some("agent-a"), None, None).await }
    });
    tokio::task::yield_now().await;
    let recorded = pm.approve(&r1, U1, Some("fine")).await.unwrap();
    answers.push(json!({"step": "approve", "recorded": recorded, "approved": w1.await.unwrap().0}));
    answers.push(
        json!({"step": "approve-again", "recorded": pm.approve(&r1, U1, None).await.unwrap()}),
    );
    let r2 = pm
        .request_approval(ask(
            "agent-a",
            "files",
            "write",
            json!({"path": "/x"}),
            None,
        ))
        .await
        .unwrap();
    let w2 = tokio::spawn({
        let pm = Arc::clone(&pm2);
        let r = r2.clone();
        async move { pm.wait_for_approval(&r, Some("agent-a"), None, None).await }
    });
    answers.push(
        json!({"step": "deny-foreign", "recorded": pm.deny(&r2, U2, Some("nope")).await.unwrap()}),
    );
    let recorded = pm.deny(&r2, U1, Some("too risky")).await.unwrap();
    answers.push(json!({"step": "deny", "recorded": recorded, "approved": w2.await.unwrap().0}));
    let r3 = pm
        .request_approval(ask(
            "agent-b",
            "shell",
            "execute",
            json!({"command": "rm"}),
            Some("run_command"),
        ))
        .await
        .unwrap();
    let w3 = tokio::spawn({
        let pm = Arc::clone(&pm2);
        let r = r3.clone();
        async move { pm.wait_for_approval(&r, Some("agent-b"), None, None).await }
    });
    // A stop of the agent releases its waits (the manager's stop hook).
    let released = pm.cancel_waits("agent-b");
    answers.push(json!({"step": "cancel", "released": released, "approved": w3.await.unwrap().0}));
    for _ in 0..200 {
        if events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["status"] == "expired")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    answers
        .push(json!({"step": "pending", "pending": pm.pending_requests(U1).await.unwrap().len()}));
    let mut ids = Vec::new();
    let rust_events = canon_permission(&Value::Array(events.lock().unwrap().clone()), &mut ids);
    let rust_answers = canon_permission(&Value::Array(answers), &mut ids);
    let rust_rows = canon_permission(&Value::Array(permission_tables(&pool).await), &mut ids);
    assert_eq!(
        rust_events, want["events"],
        "listener events differ from Node's"
    );
    assert_eq!(rust_answers, want["answers"]);
    assert_eq!(
        rust_rows, want["rows"],
        "permission rows / audit differ from Node's"
    );

    // The hub carries the event bridge's shapes (event-bridge.ts).
    let hub_events: Vec<Value> = published.lock().unwrap().iter().map(|e| json!({"type": e.kind(), "source": e.event.source, "userId": e.event.user_id, "sessionId": e.event.session_id, "payload": e.event.payload})).collect();
    assert_eq!(hub_events[0]["payload"]["workspaceId"], W);
    let hub_events = canon_permission(&Value::Array(hub_events), &mut ids);
    assert_eq!(
        hub_events[0],
        json!({"type": "permission.request", "source": "agent:agent-a", "userId": U1, "sessionId": S,
        "payload": {"requestId": "<req:1>", "toolId": "shell", "action": "execute", "toolName": "run_command", "args": {"command": "ls"},
            "workspaceId": hub_events[0]["payload"]["workspaceId"], "workspaceName": "A"}})
    );
    assert_eq!(
        hub_events[1],
        json!({"type": "permission.resolved", "source": "agent:agent-a", "userId": U1, "sessionId": S,
        "payload": {"requestId": "<req:1>", "status": "approved"}})
    );
    let statuses: Vec<&str> = hub_events
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "permission.resolved")
        .map(|e| e["payload"]["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["approved", "denied", "expired"]);
    // The REST views.
    assert_eq!(pm.pending_view(U1).await.unwrap(), json!({"requests": []}));
    assert_eq!(
        pm.respond_view(&r1, U1, true, None).await.unwrap(),
        json!({"error": "Permission request not found or already resolved"})
    );
    // An answer that lands before the agent starts waiting is not lost.
    let r5 = pm
        .request_approval(ask("agent-c", "shell", "execute", json!({}), None))
        .await
        .unwrap();
    assert!(pm.approve(&r5, U1, Some("early")).await.unwrap());
    assert_eq!(
        pm.wait_for_approval(&r5, Some("agent-c"), None, None).await,
        (true, Some("early".to_owned()))
    );
    // A zombie stop releases through the hook too.
    let r4 = pm
        .request_approval(ask(
            "ghost",
            "shell",
            "execute",
            json!({"id": 9_007_199_254_740_993_i64}),
            None,
        ))
        .await
        .unwrap();
    let view = pm.pending_view(U1).await.unwrap();
    assert_eq!(view["requests"][0]["requestId"], json!(r4));
    assert_eq!(view["requests"][0]["toolName"], "execute");
    assert_eq!(
        view["requests"][0]["args"],
        json!({"id": "9007199254740993"}),
        "the exact number, as text, for a browser"
    );
    let stored = pm.pending_requests(U1).await.unwrap();
    assert_eq!(
        stored[0].context["toolArguments"]["id"], 9_007_199_254_740_993_i64,
        "the stored call keeps the number"
    );
    manager.stop("ghost", false, None);
    for _ in 0..200 {
        if pm.pending_requests(U1).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pm.pending_requests(U1).await.unwrap().is_empty());
}

#[tokio::test]
async fn stop_all_waits_for_worker_futures_not_the_status_flip() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let manager = AgentManager::new(4);
    let agent = manager.spawn(turn_options()).unwrap();
    agent.start();
    let settled = Arc::new(AtomicBool::new(false));
    let worker = agent.worker();
    let (cancel, done) = (agent.cancelled(), Arc::clone(&settled));
    let task = tokio::spawn(async move {
        cancel.cancelled().await;
        // Cleanup after the abort, while the status already reads stopped.
        tokio::time::sleep(Duration::from_millis(150)).await;
        done.store(true, Ordering::SeqCst);
        drop(worker);
    });
    let r = manager.stop_all(Duration::from_secs(5), false).await;
    assert_eq!((r.stopped, r.still_running), (1, 0));
    assert!(
        settled.load(Ordering::SeqCst),
        "returned before the worker settled"
    );
    task.await.unwrap();

    // A worker that never settles is reported, and the wait stays bounded.
    let stuck = manager.spawn(turn_options()).unwrap();
    stuck.start();
    let _held = stuck.worker();
    let started = std::time::Instant::now();
    let r = manager.stop_all(Duration::from_millis(100), false).await;
    assert_eq!((r.stopped, r.still_running), (1, 1));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn stop_all_bounds_the_persistence_flush() {
    // A server that accepts and never answers: every row write hangs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accept = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_mins(1))
        .connect_lazy(&format!("postgres://u:p@127.0.0.1:{port}/db"))
        .unwrap();
    let manager = AgentManager::new(4);
    let _persist = AgentPersistence::attach(pool, &manager).unwrap();
    let agent = manager.spawn(turn_options()).unwrap();
    agent.start();
    let started = std::time::Instant::now();
    let r = manager.stop_all(Duration::from_millis(100), true).await;
    assert_eq!((r.stopped, r.still_running), (1, 0));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "flush waited {:?}",
        started.elapsed()
    );
    accept.abort();
}

#[tokio::test]
async fn permission_answer_reaches_the_waiter_when_post_commit_work_fails() {
    let (_pg, pool) = migrated().await;
    let pm = PermissionManager::new(pool.clone());
    let id = pm.request_approval(permission_request("a1")).await.unwrap();
    // The audit write after the commit fails; the waiter must still hear.
    exec(&pool, "ALTER TABLE audit_log RENAME TO audit_log_off").await;
    assert!(pm.approve(&id, U1, Some("ok")).await.unwrap());
    let answer = tokio::time::timeout(
        Duration::from_secs(5),
        pm.wait_for_approval(&id, Some("a1"), None, None),
    )
    .await
    .expect("waiter left hanging");
    assert_eq!(answer, (true, Some("ok".into())));
    let status = rows(&pool, "SELECT status FROM permission_requests").await;
    assert_eq!(status, [json!({"status": "approved"})]);
}
