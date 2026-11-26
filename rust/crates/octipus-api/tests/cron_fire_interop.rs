//! Firing claimed schedule hooks (plan item 3d-2), against Node.
//!
//! - Parity: the same seeded hooks fired by Node's own cron tick (workers on)
//!   and by [`cron::tick`] on a second database leave the same `hooks`,
//!   `hook_executions` and `notifications` rows, after normalising times.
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

use std::time::{Duration, Instant};

use chrono::Utc;
use common::{Node, start_pg};
use octipus_api::cron;
use octipus_api::schedule_fire::Outcome;
use serde_json::{Value, json};
use sqlx::PgPool;

const ACTIVE: &str = "00000000-0000-4000-8000-0000000d2a01";
const INACTIVE: &str = "00000000-0000-4000-8000-0000000d2a02";
const DAILY: &str = r#"{"cronExpression":"30 9 * * *","timezone":"UTC"}"#;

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

fn parity_seeds() -> Vec<Seed> {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_fires_claimed_hooks_with_the_rows_node_writes() {
    let seeds = parity_seeds();

    // Node: its boot tick claims and fires every due hook.
    let (_pg_node, url, node_db) = start_pg().await;
    seed_users(&node_db).await;
    seed(&node_db, &seeds).await;
    let node = Node::start(&url, None);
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

    // Rust: one tick on a database seeded the same way, no Node at all.
    let (_pg_rust, _url, db) = start_pg().await;
    seed_users(&db).await;
    seed(&db, &seeds).await;
    let mut outcomes = Vec::new();
    for h in cron::tick(&db, Utc::now()).await.unwrap() {
        outcomes.push(h.await.unwrap());
    }
    assert_eq!(outcomes.len(), seeds.len());
    let rust_snap = snapshot(&db).await;

    assert_eq!(
        serde_json::to_string_pretty(&rust_snap).unwrap(),
        serde_json::to_string_pretty(&node_snap).unwrap(),
        "Rust rows differ from Node's"
    );

    // What the shared rows must say, so an empty pair cannot pass.
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::NotRun).count(),
        6
    );
    assert_eq!(
        outcomes.iter().filter(|o| **o == Outcome::Failed).count(),
        6
    );
    let notes = rust_snap["notifications"].as_array().unwrap();
    let titles: Vec<&str> = notes.iter().map(|n| n[3].as_str().unwrap()).collect();
    assert_eq!(
        titles,
        [
            "Scheduled task \"after-not-started\" failed",
            "Scheduled task \"both\" failed",
            "Scheduled task \"conditions-met\" failed",
            "Scheduled task \"one-shot\" failed",
            "Scheduled task \"Täglich 😀 \"report\"\" failed",
        ],
        "first failures of a streak only (not \"again\")"
    );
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
    let hooks = rust_snap["hooks"].as_array().unwrap();
    let h = |n: u8| hooks.iter().find(|r| r[0] == id(n).as_str()).unwrap();
    assert_eq!(h(4)[1], false, "one-shot disabled");
    assert_eq!(h(4)[2], true, "one-shot has no next run");
    assert_eq!(h(2)[6], "Webhook URL not configured");
    assert_eq!(h(5)[6], Value::Null, "a declined run clears lastError");
    assert_eq!(h(7)[6], Value::Null);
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
            Duration::from_millis(200),
        )));
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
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

    // A hook whose action is not native blocks the switch.
    sqlx::query("UPDATE hooks SET action = 'spawn_agent', is_enabled = true WHERE id = $1::uuid")
        .bind(id(1))
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        cron::non_native_hooks(&db).await.unwrap(),
        [(id(1), "spawn_agent".to_owned())]
    );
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
    let outcomes = cron::tick(&db, Utc::now()).await.unwrap();
    assert_eq!(outcomes.len(), 1);
    for outcome in outcomes {
        assert_eq!(outcome.await.unwrap(), Outcome::Failed);
    }
    let counts: Vec<i32> = sqlx::query_scalar("SELECT execution_count FROM hooks ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(counts, [0, 0, 1]);
    assert!(cron::tick(&db, Utc::now()).await.unwrap().is_empty());
}

/// Local timing signal; correctness is asserted without a machine-dependent
/// threshold. Setup/migrations are excluded from the timed claim/fire path.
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
    let outcomes = cron::tick(&db, Utc::now()).await.unwrap();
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
    assert!(cron::tick(&db, Utc::now()).await.unwrap().is_empty());
    eprintln!("cron claim+fire: {} hooks in {elapsed:?}", count - before);
}
