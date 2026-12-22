//! Firing claimed schedule hooks (plan item 3d-2), against Node.
//!
//! - Parity: the same seeded hooks fired by Node's own cron tick (workers on)
//!   and by [`cron::tick`] on a second database leave the same `hooks`,
//!   `hook_executions` and `notifications` rows, after normalising times.
//! - Outbound actions: webhook and n8n hooks against a local test server on
//!   a public-range bridge address (both SSRF guards refuse loopback) leave
//!   the same rows and send the same requests; SSRF refusals carry Node's
//!   text; a DNS answer is pinned for the connect.
//! - Ownership: Node with `OCTIPUS_BACKGROUND_WORKERS=off` beside three Rust
//!   cron loops gives exactly one execution per due slot.
//!
//! Needs Docker and the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

mod common;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use common::{Node, PublicNet, start_pg};
use futures_util::StreamExt;
use octipus_api::schedule_fire::Outcome;
use octipus_api::{cron, ssrf};
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::PgPool;

const ACTIVE: &str = "00000000-0000-4000-8000-0000000d2a01";
const INACTIVE: &str = "00000000-0000-4000-8000-0000000d2a02";
const DAILY: &str = r#"{"cronExpression":"30 9 * * *","timezone":"UTC"}"#;

fn no_env() -> Arc<Env> {
    Arc::new(Env::new())
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The requests the test server saw, in arrival order.
type Seen = Arc<Mutex<Vec<Value>>>;

/// The receiving end of webhooks and n8n calls, bound to `ip`.
async fn test_server(ip: IpAddr) -> (SocketAddr, Seen) {
    let seen: Seen = Arc::default();
    let rec = Arc::clone(&seen);
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
            let rec = Arc::clone(&rec);
            async move {
                let h = |n: &str| {
                    headers
                        .get(n)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned)
                };
                let text = String::from_utf8_lossy(&body).into_owned();
                rec.lock().unwrap().push(json!({
                    "method": method.as_str(),
                    "uri": uri.to_string(),
                    "host": h("host"),
                    "contentType": h("content-type"),
                    "contentLength": h("content-length"),
                    "apiKey": h("x-n8n-api-key"),
                    "xTest": h("x-test"),
                    "body": serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
                }));
                let json = |s: StatusCode, v: Value| {
                    (
                        s,
                        [(header::CONTENT_TYPE, "application/json")],
                        v.to_string(),
                    )
                        .into_response()
                };
                let r: Response = match uri.path() {
                    "/ok" => (StatusCode::OK, "received").into_response(),
                    "/fail" => (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response(),
                    "/redirect-private" => (
                        StatusCode::FOUND,
                        [(header::LOCATION, "http://169.254.169.254/latest/meta-data")],
                    )
                        .into_response(),
                    "/redirect-ok" => {
                        (StatusCode::FOUND, [(header::LOCATION, "/ok?hop=2")]).into_response()
                    }
                    // A redirect whose body never ends: only a client that
                    // drops the hop unread gets to follow it.
                    "/redirect-stream" => (
                        StatusCode::FOUND,
                        [(header::LOCATION, "/ok?hop=stream")],
                        axum::body::Body::from_stream(
                            futures_util::stream::once(async {
                                Ok::<_, std::convert::Infallible>(Bytes::from_static(b"partial"))
                            })
                            .chain(futures_util::stream::pending()),
                        ),
                    )
                        .into_response(),
                    "/redirect-loopback" => (
                        StatusCode::FOUND,
                        [(header::LOCATION, "http://127.0.0.1:9/never")],
                    )
                        .into_response(),
                    "/redirect-link-local" => (
                        StatusCode::FOUND,
                        [(header::LOCATION, "http://169.254.1.1/never")],
                    )
                        .into_response(),
                    path if path.starts_with("/redirect-chain/") => {
                        let left: u8 = path
                            .strip_prefix("/redirect-chain/")
                            .unwrap()
                            .parse()
                            .unwrap();
                        if left == 0 {
                            (StatusCode::OK, "chain complete").into_response()
                        } else {
                            (
                                StatusCode::FOUND,
                                [(header::LOCATION, format!("/redirect-chain/{}", left - 1))],
                            )
                                .into_response()
                        }
                    }
                    "/api/v1/workflows/w-ok/execute" => {
                        json(StatusCode::OK, json!({"executionId": "e1", "data": [1, 2]}))
                    }
                    "/api/v1/workflows/w-fail/execute" => {
                        json(StatusCode::NOT_FOUND, json!({"message": "not found"}))
                    }
                    "/api/v1/workflows/w-text/execute" => {
                        (StatusCode::BAD_GATEWAY, "Bad Gateway").into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                };
                r
            }
        },
    );
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, seen)
}

/// The server's requests so far, cleared, times normalised, in a stable order
/// (hooks fire concurrently).
fn drain(seen: &Seen) -> Vec<Value> {
    let mut v: Vec<Value> = std::mem::take(&mut *seen.lock().unwrap());
    v.iter_mut().for_each(normalise);
    v.sort_by_key(Value::to_string);
    v
}

async fn seed_users(db: &PgPool) {
    sqlx::query(
        "INSERT INTO users (id, username, is_active) VALUES ($1::uuid, 'cron3d2', true), ($2::uuid, 'cron3d2-off', false)",
    )
    .bind(ACTIVE)
    .bind(INACTIVE)
    .execute(db)
    .await
    .unwrap();
}

/// A due schedule hook with a fixed id (`00…d2b<n>`), so two databases
/// compare row by row.
struct Seed {
    n: u8,
    name: &'static str,
    user: &'static str,
    trigger: &'static str,
    action: &'static str,
    action_config: &'static str,
    conditions: &'static str,
    cooldown_ms: Option<i32>,
    last_executed_min_ago: Option<i32>,
    max_executions: Option<i32>,
    execution_count: i32,
    last_error: Option<&'static str>,
}

const BASE: Seed = Seed {
    n: 0,
    name: "",
    user: ACTIVE,
    trigger: DAILY,
    action: "webhook",
    action_config: "{}",
    conditions: "[]",
    cooldown_ms: None,
    last_executed_min_ago: None,
    max_executions: None,
    execution_count: 0,
    last_error: None,
};

fn id(n: u8) -> String {
    format!("00000000-0000-4000-8000-000000d2b0{n:02}")
}

fn parity_seeds(server: SocketAddr) -> Vec<Seed> {
    let at = |path: &str| format!("http://{server}{path}");
    let hook = |url: String| leak(json!({ "webhookUrl": url }).to_string());
    vec![
        Seed {
            n: 1,
            name: "Täglich 😀 \"report\"",
            ..BASE
        },
        Seed {
            n: 2,
            name: "again",
            action_config: r#"{"webhookUrl":""}"#,
            last_error: Some("old failure"),
            ..BASE
        },
        Seed {
            n: 3,
            name: "after-not-started",
            action: "notify",
            last_error: Some("Not started: agent cap"),
            ..BASE
        },
        Seed {
            n: 4,
            name: "one-shot",
            action: "notify",
            action_config: r#"{"notifyChannels":[],"notifyMessage":"hi"}"#,
            trigger: r#"{"scheduledAt":"2026-11-26T09:00:00.000Z"}"#,
            max_executions: Some(1),
            ..BASE
        },
        Seed {
            n: 5,
            name: "cooldown",
            cooldown_ms: Some(3_600_000),
            last_executed_min_ago: Some(1),
            execution_count: 1,
            last_error: Some("stale"),
            ..BASE
        },
        Seed {
            n: 6,
            name: "exhausted",
            max_executions: Some(2),
            execution_count: 2,
            ..BASE
        },
        Seed {
            n: 7,
            name: "inactive-owner",
            user: INACTIVE,
            last_error: Some("stale"),
            ..BASE
        },
        Seed {
            n: 8,
            name: "conditions-unmet",
            conditions: r#"[{"field":"schedule.hookName","operator":"equals","value":"nope"}]"#,
            ..BASE
        },
        Seed {
            n: 9,
            name: "conditions-met",
            conditions: r#"[{"field":"schedule.hookName","operator":"equals","value":"conditions-met"},
                           {"field":"schedule.cronExpression","operator":"in","value":["30 9 * * *"]},
                           {"field":"schedule.hookName","operator":"matches","value":"^cond"}]"#,
            ..BASE
        },
        // The latest row is already this skip: not logged again.
        Seed {
            n: 10,
            name: "cooldown-repeat",
            cooldown_ms: Some(3_600_000),
            last_executed_min_ago: Some(2),
            execution_count: 1,
            ..BASE
        },
        // `scheduledTime` is a Date in Node: no string condition matches it.
        Seed {
            n: 12,
            name: "date-is-no-string",
            conditions: r#"[{"field":"schedule.scheduledTime","operator":"contains","value":"T"}]"#,
            ..BASE
        },
        // A cron hook that is also a scheduledAt one is recurring (cron wins).
        Seed {
            n: 11,
            name: "both",
            action: "notify",
            trigger: r#"{"cronExpression":"30 9 * * *","scheduledAt":"2026-11-26T09:00:00.000Z"}"#,
            ..BASE
        },
        // Outbound webhooks (item 3d-4).
        Seed {
            n: 13,
            name: "webhook-template",
            action_config: leak(
                json!({
                    "webhookUrl": at("/ok"),
                    "webhookBody": "Hook {{schedule.hookName}} at {{ schedule.cronExpression }} {{schedule.missing}} {{schedule}} {{schedule.constructor}}",
                    "webhookHeaders": {"X-Test": 1, "content-type": "text/plain"},
                })
                .to_string(),
            ),
            ..BASE
        },
        Seed {
            n: 14,
            name: "webhook-put-context",
            action_config: leak(json!({"webhookUrl": at("/ok"), "webhookMethod": "PUT"}).to_string()),
            ..BASE
        },
        Seed {
            n: 15,
            name: "webhook-500",
            action_config: hook(at("/fail")),
            ..BASE
        },
        Seed {
            n: 16,
            name: "webhook-loopback",
            action_config: hook("http://127.0.0.1:9/x".into()),
            ..BASE
        },
        Seed {
            n: 17,
            name: "webhook-localhost",
            action_config: hook("http://localhost:9/".into()),
            ..BASE
        },
        Seed {
            n: 18,
            name: "webhook-redirect-metadata",
            action_config: hook(at("/redirect-private")),
            ..BASE
        },
        Seed {
            n: 19,
            name: "webhook-redirect-ok",
            action_config: hook(at("/redirect-ok")),
            ..BASE
        },
        Seed {
            n: 20,
            name: "n8n-unconfigured",
            action: "n8n_workflow",
            action_config: r#"{"workflowId":"w-ok"}"#,
            ..BASE
        },
        Seed {
            n: 21,
            name: "webhook-link-local-v6",
            action_config: hook("http://[fe80::1]/".into()),
            ..BASE
        },
        Seed {
            n: 22,
            name: "webhook-scheme",
            action_config: hook("ftp://files.example/".into()),
            ..BASE
        },
        Seed {
            n: 23,
            name: "webhook-integer-host",
            action_config: hook("http://2852039166/latest".into()),
            ..BASE
        },
    ]
}

fn n8n_seeds() -> Vec<Seed> {
    let n8n = |n: u8, name: &'static str, config: Value| Seed {
        n,
        name,
        action: "n8n_workflow",
        action_config: leak(config.to_string()),
        ..BASE
    };
    vec![
        n8n(
            1,
            "n8n-ok",
            json!({"workflowId": "w-ok", "workflowData": {"a": 1, "triggerContext": "overridden"}}),
        ),
        n8n(2, "n8n-no-id", json!({"workflowData": {"a": 1}})),
        n8n(3, "n8n-404", json!({"workflowId": "w-fail"})),
        n8n(4, "n8n-text", json!({"workflowId": "w-text"})),
        n8n(
            5,
            "n8n-numeric-id",
            json!({"workflowId": 42, "workflowData": "ab"}),
        ),
    ]
}

async fn seed(db: &PgPool, seeds: &[Seed]) {
    for s in seeds {
        sqlx::query(
            "INSERT INTO hooks (id, user_id, name, trigger, trigger_config, action, action_config, conditions,
                                cooldown_ms, last_executed_at, max_executions, execution_count, last_error, is_enabled, next_run_at)
             VALUES ($1::uuid, $2::uuid, $3, 'schedule', $4::jsonb, $5::action_type, $6::jsonb, $7::jsonb,
                     $8, now() - $9 * interval '1 minute', $10, $11, $12, true, now() - interval '5 minutes')",
        )
        .bind(id(s.n))
        .bind(s.user)
        .bind(s.name)
        .bind(s.trigger)
        .bind(s.action)
        .bind(s.action_config)
        .bind(s.conditions)
        .bind(s.cooldown_ms)
        .bind(s.last_executed_min_ago)
        .bind(s.max_executions)
        .bind(s.execution_count)
        .bind(s.last_error)
        .execute(db)
        .await
        .unwrap();
    }
    if !seeds.iter().any(|s| s.n == 10) {
        return;
    }
    sqlx::query(
        "INSERT INTO hook_executions (hook_id, source, status, trigger_type, action_type, result, error, duration_ms, trigger_context, created_at)
         VALUES ($1::uuid, 'hook', 'skipped', 'schedule', 'webhook', '{\"skipped\":\"cooldown\"}', 'cooldown', 0, '{}', now() - interval '1 minute')",
    )
    .bind(id(10))
    .execute(db)
    .await
    .unwrap();
}

fn rows(v: Vec<Vec<Value>>) -> Value {
    Value::Array(v.into_iter().map(Value::Array).collect())
}

/// Replace a time-dependent value with a marker after checking its shape.
fn normalise(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match (k.as_str(), &*x) {
                    ("scheduledTime", Value::String(s)) => {
                        assert!(
                            chrono::DateTime::parse_from_rfc3339(s).is_ok()
                                && s.len() == 24
                                && s.ends_with('Z'),
                            "{s}"
                        );
                        *x = json!("<time>");
                    }
                    ("cooldownRemainingMs", Value::Number(n)) => {
                        let ms = n.as_i64().unwrap();
                        assert!(ms > 0 && ms <= 3_600_000, "{ms}");
                        *x = json!("<ms>");
                    }
                    _ => normalise(x),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(normalise),
        _ => {}
    }
}

/// The rows a schedule run writes, times reduced to what must agree.
async fn snapshot(db: &PgPool) -> Value {
    let hooks: Vec<(String, bool, bool, bool, i32, bool, Option<String>, bool)> = sqlx::query_as(
        "SELECT id::text, is_enabled, next_run_at IS NULL, coalesce(next_run_at > now(), false),
                execution_count, coalesce(last_executed_at > now() - interval '30 seconds', false), last_error, updated_at <> created_at
           FROM hooks ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let execs: Vec<(String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, bool, Option<String>, bool)> =
        sqlx::query_as(
            "SELECT hook_id::text, source::text, status::text, trigger_type, action_type, result::text, error,
                    duration_ms IS NOT NULL, trigger_context::text, user_id IS NULL
               FROM hook_executions ORDER BY hook_id, created_at",
        )
        .fetch_all(db)
        .await
        .unwrap();
    let notes: Vec<(
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        String,
        bool,
    )> = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, type, title, body, metadata::text, read
           FROM notifications ORDER BY title",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let parse = |s: Option<String>| s.map_or(Value::Null, |s| serde_json::from_str(&s).unwrap());
    let mut snap = json!({
        "hooks": rows(hooks.into_iter().map(|h| vec![h.0.into(), h.1.into(), h.2.into(), h.3.into(), h.4.into(), h.5.into(), h.6.into(), h.7.into()]).collect()),
        "executions": rows(execs.into_iter().map(|e| vec![e.0.into(), e.1.into(), e.2.into(), e.3.into(), e.4.into(), parse(e.5), e.6.into(), e.7.into(), parse(e.8), e.9.into()]).collect()),
        "notifications": rows(notes.into_iter().map(|n| vec![n.0.into(), n.1.into(), n.2.into(), n.3.into(), n.4.into(), parse(Some(n.5)), n.6.into()]).collect()),
    });
    normalise(&mut snap);
    snap
}

/// Fire `seeds` once by Node's boot tick and once by [`cron::tick`] on a
/// second database: both row snapshots, what the server saw each time, and
/// the Rust outcomes.
async fn node_and_rust(
    seeds: &[Seed],
    node_env: &[(&str, &str)],
    rust_env: Env,
    seen: &Seen,
) -> (Value, Value, Vec<Value>, Vec<Value>, Vec<Outcome>) {
    // Node: its boot tick claims and fires every due hook.
    let (_pg_node, url, node_db) = start_pg().await;
    seed_users(&node_db).await;
    seed(&node_db, seeds).await;
    let node = Node::start_with(&url, None, node_env);
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut last = Value::Null;
    let mut stable_since = Instant::now();
    loop {
        let snap = snapshot(&node_db).await;
        let all_claimed = cron::due_hooks(&node_db, Utc::now())
            .await
            .unwrap()
            .is_empty();
        if snap != last {
            last = snap;
            stable_since = Instant::now();
        } else if all_claimed && stable_since.elapsed() > Duration::from_secs(4) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Node did not settle:\n{}",
            node.log_text()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    drop(node);
    let node_snap = snapshot(&node_db).await;
    let node_seen = drain(seen);

    // Rust: one tick on a database seeded the same way, no Node at all.
    let (_pg_rust, _url, db) = start_pg().await;
    seed_users(&db).await;
    seed(&db, seeds).await;
    let mut outcomes = Vec::new();
    for h in cron::tick(&db, &Arc::new(rust_env), Utc::now())
        .await
        .unwrap()
    {
        let fired = tokio::time::timeout(Duration::from_mins(1), h).await;
        outcomes.push(fired.expect("a Rust hook did not finish").unwrap());
    }
    assert_eq!(outcomes.len(), seeds.len());
    let rust_snap = snapshot(&db).await;
    (node_snap, rust_snap, node_seen, drain(seen), outcomes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_fires_claimed_hooks_with_the_rows_node_writes() {
    let net = PublicNet::create(33);
    let (server, seen) = test_server(net.gateway).await;
    let seeds = parity_seeds(server);
    let (node_snap, rust_snap, node_seen, rust_seen, outcomes) =
        node_and_rust(&seeds, &[], Env::new(), &seen).await;

    assert_eq!(
        serde_json::to_string_pretty(&rust_snap).unwrap(),
        serde_json::to_string_pretty(&node_snap).unwrap(),
        "Rust rows differ from Node's"
    );
    assert_eq!(
        serde_json::to_string_pretty(&rust_seen).unwrap(),
        serde_json::to_string_pretty(&node_seen).unwrap(),
        "Rust sent other requests than Node"
    );

    // What the shared rows must say, so an empty pair cannot pass.
    let count = |o: Outcome| outcomes.iter().filter(|x| **x == o).count();
    assert_eq!(count(Outcome::NotRun), 6);
    assert_eq!(count(Outcome::Success), 3);
    assert_eq!(count(Outcome::Failed), 14);
    let notes = rust_snap["notifications"].as_array().unwrap();
    let titles: Vec<&str> = notes.iter().map(|n| n[3].as_str().unwrap()).collect();
    assert_eq!(titles.len(), 13, "{titles:?}");
    assert!(
        !titles.contains(&"Scheduled task \"again\" failed"),
        "first failures of a streak only"
    );
    for ok in [
        "webhook-template",
        "webhook-put-context",
        "webhook-redirect-ok",
    ] {
        assert!(!titles.contains(&format!("Scheduled task \"{ok}\" failed").as_str()));
    }
    let execs = rust_snap["executions"].as_array().unwrap();
    let skipped: Vec<(&str, &str)> = execs
        .iter()
        .filter(|e| e[2] == "skipped")
        .map(|e| (e[0].as_str().unwrap(), e[6].as_str().unwrap()))
        .collect();
    assert_eq!(
        skipped,
        [
            (id(5).as_str(), "cooldown"),
            (id(6).as_str(), "max_executions"),
            (id(10).as_str(), "cooldown"),
        ]
    );
    let exec = |n: u8| execs.iter().find(|e| e[0] == id(n).as_str()).unwrap();
    assert_eq!(exec(13)[2], "success");
    assert_eq!(exec(13)[5], json!({"status": 200, "body": "received"}));
    assert_eq!(exec(15)[2], "error");
    assert_eq!(exec(15)[5], json!({"status": 500, "body": "boom"}));
    let hooks = rust_snap["hooks"].as_array().unwrap();
    let h = |n: u8| hooks.iter().find(|r| r[0] == id(n).as_str()).unwrap();
    assert_eq!(h(4)[1], false, "one-shot disabled");
    assert_eq!(h(4)[2], true, "one-shot has no next run");
    assert_eq!(h(2)[6], "Webhook URL not configured");
    assert_eq!(h(5)[6], Value::Null, "a declined run clears lastError");
    assert_eq!(h(7)[6], Value::Null);
    let blocked = "Webhook URL blocked: URL blocked (SSRF guard): ";
    for (n, reason) in [
        (16, "IP 127.0.0.1 is in a private/reserved range"),
        (17, "Localhost URLs are not allowed"),
        (18, "IP 169.254.169.254 is in a private/reserved range"),
        (21, "IP fe80::1 is in a private/reserved range"),
        (22, "Disallowed scheme: ftp:"),
        (23, "IP 169.254.169.254 is in a private/reserved range"),
    ] {
        assert_eq!(h(n)[6], format!("{blocked}{reason}"), "hook {n}");
    }
    assert_eq!(h(15)[6], "The action did not succeed");
    assert_eq!(h(20)[6], "N8N not configured");

    // The requests: template rendered, headers joined, context as the
    // default body, the redirect followed with method and body kept, and
    // nothing sent towards the metadata address.
    let uris: Vec<&str> = rust_seen
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris.iter().filter(|u| **u == "/redirect-private").count(),
        1
    );
    assert!(uris.contains(&"/ok?hop=2"), "{uris:?}");
    let template = rust_seen
        .iter()
        .find(|r| r["body"].as_str().is_some_and(|b| b.starts_with("Hook ")))
        .unwrap();
    assert_eq!(
        template["body"],
        "Hook webhook-template at 30 9 * * * {{schedule.missing}} [object Object] function Object() { [native code] }"
    );
    assert_eq!(template["contentType"], "application/json, text/plain");
    assert_eq!(template["xTest"], "1");
    let put = rust_seen.iter().find(|r| r["method"] == "PUT").unwrap();
    assert_eq!(
        put["body"],
        json!({"schedule": {"cronExpression": "30 9 * * *", "scheduledTime": "<time>", "hookName": "webhook-put-context"}})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn n8n_workflows_match_node() {
    let net = PublicNet::create(34);
    let (server, seen) = test_server(net.gateway).await;
    let n8n_url = format!("http://{server}");
    let seeds = n8n_seeds();
    let vars = [
        ("N8N_URL", n8n_url.as_str()),
        ("N8N_API_KEY", "test-only-n8n-key"),
    ];
    let env: Env = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let (node_snap, rust_snap, node_seen, rust_seen, outcomes) =
        node_and_rust(&seeds, &vars, env, &seen).await;

    assert_eq!(
        serde_json::to_string_pretty(&rust_snap).unwrap(),
        serde_json::to_string_pretty(&node_snap).unwrap(),
        "Rust rows differ from Node's"
    );
    assert_eq!(
        serde_json::to_string_pretty(&rust_seen).unwrap(),
        serde_json::to_string_pretty(&node_seen).unwrap(),
        "Rust sent other requests than Node"
    );
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::Success).count(),
        1
    );
    let hooks = rust_snap["hooks"].as_array().unwrap();
    let h = |n: u8| hooks.iter().find(|r| r[0] == id(n).as_str()).unwrap();
    assert_eq!(h(1)[6], Value::Null);
    assert_eq!(h(2)[6], "Workflow ID not specified");
    assert_eq!(h(3)[6], "The action did not succeed");
    assert_eq!(
        h(4)[6],
        "Unexpected token 'B', \"Bad Gateway\" is not valid JSON"
    );
    assert_eq!(h(5)[6], "Unexpected end of JSON input");
    let execs = rust_snap["executions"].as_array().unwrap();
    let exec = |n: u8| execs.iter().find(|e| e[0] == id(n).as_str()).unwrap();
    assert_eq!(exec(1)[5], json!({"executionId": "e1", "data": [1, 2]}));
    assert_eq!(exec(3)[5], json!({"message": "not found"}));
    let ok = rust_seen
        .iter()
        .find(|r| r["uri"] == "/api/v1/workflows/w-ok/execute")
        .unwrap();
    assert_eq!(ok["method"], "POST");
    assert_eq!(ok["apiKey"], "test-only-n8n-key");
    assert_eq!(
        ok["body"],
        json!({"a": 1, "triggerContext": {"schedule": {"cronExpression": "30 9 * * *", "scheduledTime": "<time>", "hookName": "n8n-ok"}}})
    );
    let numeric = rust_seen
        .iter()
        .find(|r| r["uri"] == "/api/v1/workflows/42/execute")
        .unwrap();
    assert_eq!(numeric["body"]["0"], "a");
    assert_eq!(numeric["body"]["1"], "b");
}

/// Redirect budget counts hops, and every followed hop must pass the guard.
/// A redirect with an endless body is followed without reading it, and an
/// exact-case `Content-Type` header replaces the default like an object
/// spread. Compare both the persisted outcomes and the exact requests
/// against Node.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbound_redirect_boundaries_match_node() {
    let net = PublicNet::create(36);
    let (server, seen) = test_server(net.gateway).await;
    let url = |path: &str| format!("http://{server}{path}");
    let seeds: Vec<Seed> = [
        (1, "five-redirects", json!({"webhookUrl": url("/redirect-chain/5")})),
        (2, "six-redirects", json!({"webhookUrl": url("/redirect-chain/6")})),
        (3, "redirect-loopback", json!({"webhookUrl": url("/redirect-loopback")})),
        (4, "redirect-link-local", json!({"webhookUrl": url("/redirect-link-local")})),
        (5, "redirect-streaming-body", json!({"webhookUrl": url("/redirect-stream")})),
        (
            6,
            "content-type-override",
            json!({"webhookUrl": url("/ok"), "webhookBody": "plain", "webhookHeaders": {"Content-Type": "text/plain"}}),
        ),
    ]
    .into_iter()
    .map(|(n, name, config)| Seed {
        n,
        name,
        action_config: leak(config.to_string()),
        ..BASE
    })
    .collect();
    let (node_snap, rust_snap, node_seen, rust_seen, outcomes) =
        node_and_rust(&seeds, &[], Env::new(), &seen).await;
    assert_eq!(rust_snap, node_snap, "Rust rows differ from Node's");
    assert_eq!(rust_seen, node_seen, "Rust sent other requests than Node");
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::Success).count(),
        3
    );
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::Failed).count(),
        3
    );
    let execs = rust_snap["executions"].as_array().unwrap();
    let exec = |n: u8| execs.iter().find(|e| e[0] == id(n)).unwrap();
    assert_eq!(exec(1)[5], json!({"status": 200, "body": "chain complete"}));
    assert_eq!(exec(2)[5], json!({"status": 302, "body": ""}));
    assert_eq!(exec(5)[5], json!({"status": 200, "body": "received"}));
    let plain: Vec<_> = rust_seen.iter().filter(|r| r["body"] == "plain").collect();
    assert_eq!(plain.len(), 1);
    assert_eq!(
        plain[0]["contentType"], "text/plain",
        "replaced, not appended"
    );
    assert!(
        rust_seen.iter().any(|r| r["uri"] == "/ok?hop=stream"),
        "the streaming redirect was followed"
    );
    let hooks = rust_snap["hooks"].as_array().unwrap();
    for (n, ip) in [(3, "127.0.0.1"), (4, "169.254.1.1")] {
        let hook = hooks.iter().find(|h| h[0] == id(n)).unwrap();
        assert_eq!(
            hook[6],
            format!(
                "Webhook URL blocked: URL blocked (SSRF guard): IP {ip} is in a private/reserved range"
            )
        );
    }
    for name in ["five-redirects", "six-redirects"] {
        assert_eq!(
            rust_seen
                .iter()
                .filter(|r| r["body"]["schedule"]["hookName"] == name)
                .count(),
            6,
            "one initial request plus at most five followed redirects"
        );
    }
    assert_eq!(
        rust_seen.len(),
        17,
        "no request reaches refused redirect targets"
    );
}

/// A DNS answer changes between requests to the same name. The second hop
/// must resolve again and refuse the new private address before connecting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_fetch_rechecks_dns_on_redirect() {
    let net = PublicNet::create(37);
    let (server, seen) = test_server(net.gateway).await;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let resolve = |host: String| {
        assert_eq!(host, "rebind.invalid");
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let address = if n == 0 {
            net.gateway
        } else {
            "10.0.0.1".parse().unwrap()
        };
        async move { Ok(vec![address]) }
    };
    let req = ssrf::Request {
        method: "POST".into(),
        headers: vec![],
        body: Some(b"payload".to_vec()),
    };
    let result = ssrf::fetch_guarded(
        &format!("http://rebind.invalid:{}/redirect-ok", server.port()),
        &req,
        5,
        &resolve,
    )
    .await;
    assert_eq!(
        result,
        Err("URL blocked (SSRF guard): IP 10.0.0.1 is in a private/reserved range".into())
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let received = drain(&seen);
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["uri"], "/redirect-ok");
    assert_eq!(received[0]["body"], "payload");
}

/// `fetchGuarded` on a DNS name: the connect goes to the vetted address (the
/// name resolves nowhere else), Host keeps the name, and a resolver that
/// answers with a private address anywhere in its list is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_fetch_pins_the_vetted_address() {
    let net = PublicNet::create(35);
    let (server, seen) = test_server(net.gateway).await;
    let gateway = net.gateway;
    let pinned = move |_: String| async move { Ok(vec![gateway]) };
    let req = ssrf::Request {
        method: "post".into(),
        headers: vec![
            ("Content-Type".into(), "application/json".into()),
            ("Accept-Encoding".into(), "gzip".into()),
        ],
        body: Some(b"{}".to_vec()),
    };
    let url = format!("http://pinned.invalid:{}/redirect-ok", server.port());
    let res = ssrf::fetch_guarded(&url, &req, 5, &pinned).await.unwrap();
    assert_eq!(
        res,
        ssrf::Response {
            status: 200,
            body: "received".into()
        }
    );
    let hops = drain(&seen);
    assert_eq!(hops.len(), 2, "{hops:?}");
    for r in &hops {
        assert_eq!(r["host"], format!("pinned.invalid:{}", server.port()));
        assert_eq!(r["method"], "POST");
        assert_eq!(r["contentLength"], "2");
    }

    // No redirects left: the 3xx itself is the answer.
    let res = ssrf::fetch_guarded(&url, &req, 0, &pinned).await.unwrap();
    assert_eq!(res.status, 302);
    drain(&seen);

    let rebinding = move |_: String| async move { Ok(vec![gateway, "10.1.2.3".parse().unwrap()]) };
    assert_eq!(
        ssrf::fetch_guarded(&url, &req, 5, &rebinding).await,
        Err("URL blocked (SSRF guard): IP 10.1.2.3 is in a private/reserved range".into())
    );
    assert!(drain(&seen).is_empty(), "nothing sent to a refused name");

    // Nothing listens on port 9 of the pinned address.
    let refused = ssrf::fetch_guarded("http://pinned.invalid:9/", &req, 5, &pinned).await;
    assert_eq!(refused, Err(format!("connect ECONNREFUSED {gateway}:9")));
    let literal = ssrf::fetch_guarded(&format!("http://{gateway}:9/"), &req, 5, &pinned).await;
    assert_eq!(literal, Err("fetch failed".into()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_loops_own_the_topic_beside_node_with_workers_off() {
    let (_pg, url, db) = start_pg().await;
    seed_users(&db).await;
    let mut seeds = Vec::new();
    for n in 1..=6 {
        seeds.push(Seed {
            n,
            name: "recurring",
            ..BASE
        });
    }
    for n in 7..=9 {
        seeds.push(Seed {
            n,
            name: "once",
            action: "notify",
            trigger: r#"{"scheduledAt":"2026-11-26T09:00:00.000Z"}"#,
            ..BASE
        });
    }
    seed(&db, &seeds).await;
    assert!(cron::non_native_hooks(&db).await.unwrap().is_empty());

    let node = Node::start(&url, Some("off"));
    let mut loops = Vec::new();
    for _ in 0..3 {
        let pool = PgPool::connect(&url).await.unwrap();
        loops.push(tokio::spawn(cron::run_loop(
            pool,
            no_env(),
            Duration::from_millis(200),
        )));
    }
    // Fires run detached from the loop that claimed them, so a fixed sleep
    // read the rows while a claimed hook's fire was still in flight under
    // load. Wait until all nine fired, then keep the three loops ticking a
    // while longer so a second claim of any slot still has its chance.
    let deadline = Instant::now() + Duration::from_mins(3);
    loop {
        let fired: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM hooks h WHERE h.execution_count >= 1
               AND EXISTS (SELECT 1 FROM hook_executions e WHERE e.hook_id = h.id)",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let notes: i64 =
            sqlx::query_scalar("SELECT count(*) FROM notifications WHERE type = 'schedule_failed'")
                .fetch_one(&db)
                .await
                .unwrap();
        if fired == 9 && notes >= 9 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "only {fired}/9 hooks fired, {notes}/9 notifications after 3 min:\n{}",
            node.log_text()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    for l in &loops {
        l.abort();
    }

    let per_hook: Vec<(String, i64)> = sqlx::query_as(
        "SELECT h.id::text, count(e.id) FROM hooks h LEFT JOIN hook_executions e ON e.hook_id = h.id GROUP BY h.id ORDER BY h.id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(per_hook.len(), 9);
    for (hook, n) in &per_hook {
        assert_eq!(*n, 1, "exactly one execution of the due slot of {hook}");
    }
    let counts: Vec<i32> = sqlx::query_scalar("SELECT execution_count FROM hooks ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(counts, [1; 9]);
    let notes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM notifications WHERE type = 'schedule_failed'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(notes, 9);
    let log = node.log_text();
    assert!(!log.contains("Starting cron loop"), "{log}");
    assert!(!log.contains("Processing due scheduled hooks"), "{log}");

    // Every action Node knows runs natively (soak 2e2e9836): a scheduled
    // spawn no longer blocks the switch.
    sqlx::query("UPDATE hooks SET action = 'spawn_agent', is_enabled = true WHERE id = $1::uuid")
        .bind(id(1))
        .execute(&db)
        .await
        .unwrap();
    assert!(cron::non_native_hooks(&db).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_guard_ignores_disabled_and_non_schedule_hooks() {
    let (_pg, _url, db) = start_pg().await;
    seed_users(&db).await;
    seed(
        &db,
        &[
            Seed {
                n: 1,
                name: "disabled",
                action: "spawn_agent",
                ..BASE
            },
            Seed {
                n: 2,
                name: "event",
                action: "execute_tool",
                ..BASE
            },
            Seed {
                n: 3,
                name: "native",
                ..BASE
            },
        ],
    )
    .await;
    sqlx::query("UPDATE hooks SET is_enabled = false WHERE id = $1::uuid")
        .bind(id(1))
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE hooks SET trigger = 'message_received' WHERE id = $1::uuid")
        .bind(id(2))
        .execute(&db)
        .await
        .unwrap();
    assert!(cron::non_native_hooks(&db).await.unwrap().is_empty());
    let outcomes = cron::tick(&db, &no_env(), Utc::now()).await.unwrap();
    assert_eq!(outcomes.len(), 1);
    for outcome in outcomes {
        assert_eq!(outcome.await.unwrap(), Outcome::Failed);
    }
    let counts: Vec<i32> = sqlx::query_scalar("SELECT execution_count FROM hooks ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(counts, [0, 0, 1]);
    assert!(
        cron::tick(&db, &no_env(), Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
}

/// Local timing signal; correctness is asserted without a machine-dependent
/// threshold. Setup/migrations are excluded from the timed claim/fire path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in successful webhook delivery timing; no machine-dependent pass threshold"]
async fn benchmark_successful_webhook_batch() {
    let net = PublicNet::create(38);
    let (server, seen) = test_server(net.gateway).await;
    let (_pg, _url, db) = start_pg().await;
    seed_users(&db).await;
    let config = leak(json!({"webhookUrl": format!("http://{server}/ok")}).to_string());
    let seeds: Vec<Seed> = (1..=32)
        .map(|n| Seed {
            n,
            name: "outbound-benchmark",
            action_config: config,
            ..BASE
        })
        .collect();
    seed(&db, &seeds).await;
    let started = Instant::now();
    let outcomes = cron::tick(&db, &no_env(), Utc::now()).await.unwrap();
    assert_eq!(outcomes.len(), seeds.len());
    for outcome in outcomes {
        assert_eq!(outcome.await.unwrap(), Outcome::Success);
    }
    let elapsed = started.elapsed();
    let received = drain(&seen);
    assert_eq!(received.len(), 32);
    assert!(
        received
            .iter()
            .all(|r| r["uri"] == "/ok" && r["method"] == "POST")
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM hook_executions WHERE status = 'success'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(count, 32);
    assert!(
        cron::tick(&db, &no_env(), Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    eprintln!("cron claim+fire+webhook delivery: {count} hooks in {elapsed:?}");
}

/// Timing for the configuration-error path, without outbound delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in cron batch timing; no machine-dependent pass threshold"]
async fn benchmark_claim_and_fire_batch() {
    let (_pg, _url, db) = start_pg().await;
    seed_users(&db).await;
    let seeds: Vec<Seed> = (1..=32)
        .map(|n| Seed {
            n,
            name: "benchmark",
            ..BASE
        })
        .collect();
    seed(&db, &seeds).await;
    // The shared seed helper also inserts hook 10's historical skip row.
    // Measure rows produced by this tick, not that pre-existing history.
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_executions")
        .fetch_one(&db)
        .await
        .unwrap();
    let started = Instant::now();
    let outcomes = cron::tick(&db, &no_env(), Utc::now()).await.unwrap();
    assert_eq!(outcomes.len(), seeds.len());
    for outcome in outcomes {
        assert_eq!(outcome.await.unwrap(), Outcome::Failed);
    }
    let elapsed = started.elapsed();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_executions")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count - before, 32);
    assert!(
        cron::tick(&db, &no_env(), Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    eprintln!("cron claim+fire: {} hooks in {elapsed:?}", count - before);
}
