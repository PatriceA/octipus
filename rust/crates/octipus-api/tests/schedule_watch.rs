//! A scheduled agent run with a `watch` (docs/HOOKS.md#watch): fired by the
//! real cron tick against a fake model that counts its calls. Unchanged
//! sources after a successful run cost no model call; everything uncertain
//! runs. Needs Docker; the container is removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use octipus_api::pipeline::Native;
use octipus_api::schedule_fire::Outcome;
use octipus_api::{AppState, cron, router, schedule_actions};
use octipus_core::config::Env;
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-1111111110a1";

/// SQL the model runs while it answers: what the run itself changes.
type During = Arc<Mutex<Option<String>>>;

/// What the model answers.
type Says = Arc<Mutex<&'static str>>;

struct Install {
    _pg: common::Pg,
    pool: PgPool,
    _state: Arc<AppState>,
    files: std::path::PathBuf,
    _dir: tempfile::TempDir,
    calls: Arc<AtomicUsize>,
    during: During,
    says: Says,
    prompts: Arc<Mutex<String>>,
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

fn answer(body: &Value, says: &str) -> Response {
    let usage = json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
    if body["stream"] != json!(true) {
        return axum::Json(json!({"id": "c", "object": "chat.completion", "created": 0, "model": body["model"],
            "choices": [{"index": 0, "message": {"role": "assistant", "content": says}, "finish_reason": "stop"}],
            "usage": usage}))
        .into_response();
    }
    let text: String = [
        json!([{"index": 0, "delta": {"role": "assistant", "content": says}, "finish_reason": null}]),
        json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]),
        json!([]),
    ]
    .into_iter()
    .map(|choices| {
        let mut chunk = json!({"id": "c", "object": "chat.completion.chunk", "created": 0,
            "model": body["model"], "choices": choices});
        if chunk["choices"] == json!([]) {
            chunk["usage"] = usage.clone();
        }
        format!("data: {chunk}\n\n")
    })
    .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
    .collect();
    ([("content-type", "text/event-stream")], text).into_response()
}

async fn install() -> Install {
    let (pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let files = dir
        .path()
        .join(format!("users/{ALICE}/workspaces/default/files"));
    std::fs::create_dir_all(&files).unwrap();
    let (calls, during) = (Arc::new(AtomicUsize::new(0)), During::default());
    let (says, prompts): (Says, Arc<Mutex<String>>) =
        (Arc::new(Mutex::new("done")), Arc::default());
    let (seen, act, db) = (Arc::clone(&calls), Arc::clone(&during), pool.clone());
    let (say, asked) = (Arc::clone(&says), Arc::clone(&prompts));
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let (seen, act, db) = (Arc::clone(&seen), Arc::clone(&act), db.clone());
            let say = *say.lock().unwrap();
            *asked.lock().unwrap() = body.to_string();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                let sql = act.lock().unwrap().take();
                if let Some(sql) = sql {
                    exec(&db, &sql).await;
                }
                answer(&body, say)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin, is_active) VALUES ('{ALICE}', 'alice', false, true);
             INSERT INTO settings (key, value, value_type, category)
               VALUES ('workspace.rootPath', '{}', 'string', 'test'),
                      ('permissions.rules', '{{\"allow\": [\"shell(*)\"], \"deny\": [\"shell(forbidden:*)\"]}}', 'json', 'test');
             INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
               VALUES ('m', 'custom-openai', 'm', '{endpoint}',
                 '{{\"customProvider\": {{\"auth\": {{\"type\": \"none\"}}, \"pathOverride\": \"/chat/completions\"}},
                    \"dataPolicy\": {{\"hosting\": \"cloud\"}}}}', true, true, true);",
            dir.path().display(),
        ),
    )
    .await;
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into()])
            .with_native(Native::new(
                pool.clone(),
                HashMap::from([(
                    "MASTER_KEY".to_owned(),
                    "test-only-master-key-0123456789abcdef".to_owned(),
                )]),
            )),
    );
    let _ = router(Arc::clone(&state));
    schedule_actions::bind(&state);
    Install {
        _pg: pg,
        pool,
        _state: state,
        files,
        _dir: dir,
        calls,
        during,
        says,
        prompts,
    }
}

impl Install {
    /// A recurring agent hook that watches `watch`.
    async fn hook(&self, watch: &Value) -> String {
        sqlx::query_scalar(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled)
             VALUES ($1::uuid, 'w', 'schedule', $2::jsonb, 'spawn_agent',
                     '{\"agentPrompt\": \"Check it\", \"orchestrated\": true}', true) RETURNING id::text",
        )
        .bind(ALICE)
        .bind(json!({"cronExpression": "30 9 * * *", "timezone": "UTC", "watch": watch}).to_string())
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// Make the hook due and fire it: how it came out, and whether the model
    /// was called.
    async fn fire(&self, id: &str) -> (Outcome, bool) {
        self.fire_at(id, Utc::now()).await
    }

    async fn fire_at(&self, id: &str, now: DateTime<Utc>) -> (Outcome, bool) {
        sqlx::query(
            "UPDATE hooks SET next_run_at = now() - interval '1 minute' WHERE id = $1::uuid",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .unwrap();
        let before = self.calls.load(Ordering::SeqCst);
        let mut runs = cron::tick(&self.pool, &Arc::new(Env::new()), now)
            .await
            .unwrap();
        assert_eq!(runs.len(), 1);
        let outcome = tokio::time::timeout(Duration::from_mins(1), runs.remove(0))
            .await
            .unwrap()
            .unwrap();
        (outcome, self.calls.load(Ordering::SeqCst) > before)
    }

    async fn watch_state(&self, id: &str) -> Value {
        let text: Option<String> = sqlx::query_scalar(
            "SELECT (trigger_config->'watchState')::text FROM hooks WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        text.map_or(Value::Null, |t| serde_json::from_str(&t).unwrap())
    }

    /// `(status, result)` of the hook's executions, oldest first.
    async fn log(&self, id: &str) -> Vec<(String, Value)> {
        sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT status::text, result::text FROM hook_executions
              WHERE hook_id = $1::uuid ORDER BY created_at, id",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(s, r)| {
            (
                s,
                r.map_or(Value::Null, |r| serde_json::from_str(&r).unwrap()),
            )
        })
        .collect()
    }
}

const RAN: (Outcome, bool) = (Outcome::Success, true);
const SKIPPED: (Outcome, bool) = (Outcome::Skipped, false);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unchanged_schedule_costs_no_model_call_and_a_change_runs() {
    let t = install().await;
    let id = t
        .hook(&json!([{"kind": "file", "path": "notes.md"}, {"kind": "tasks"}]))
        .await;
    // The first run has nothing to compare with. It adds a task itself,
    // which is no change for the next run.
    *t.during.lock().unwrap() = Some(format!(
        "INSERT INTO tasks (user_id, title) VALUES ('{ALICE}', 'made by the run')"
    ));
    assert_eq!(t.fire(&id).await, RAN);
    assert_eq!(t.watch_state(&id).await["outcome"], "success");
    assert_eq!(t.fire(&id).await, SKIPPED);
    assert_eq!(t.fire(&id).await, SKIPPED);
    let log = t.log(&id).await;
    let statuses: Vec<&str> = log.iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(statuses, ["success", "skipped", "skipped"]);
    assert_eq!(log[1].1["reason"], "unchanged");
    assert_eq!(
        log[1].1["fingerprint"],
        t.watch_state(&id).await["fingerprint"]
    );
    // A skip is not an execution of the hook.
    let count: i32 = sqlx::query_scalar("SELECT execution_count FROM hooks WHERE id = $1::uuid")
        .bind(&id)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // The watched file appears.
    std::fs::write(t.files.join("notes.md"), "one").unwrap();
    assert_eq!(t.fire(&id).await, RAN);
    assert_eq!(t.fire(&id).await, SKIPPED);
    // A task changes.
    exec(
        &t.pool,
        "UPDATE tasks SET title = 'x', updated_at = now() + interval '1 second'",
    )
    .await;
    assert_eq!(t.fire(&id).await, RAN);
    assert_eq!(t.fire(&id).await, SKIPPED);
    // The prompt changes.
    exec(
        &t.pool,
        "UPDATE hooks SET action_config = action_config || '{\"agentPrompt\": \"Look again\"}'",
    )
    .await;
    assert_eq!(t.fire(&id).await, RAN);
    assert_eq!(t.fire(&id).await, SKIPPED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_uncertain_always_runs() {
    let t = install().await;
    // A source that cannot be read: outside the workspace, and a mailbox
    // nobody connected.
    for watch in [
        json!([{"kind": "tasks"}, {"kind": "file", "path": "../../../../../secret"}]),
        json!([{"kind": "inbox"}]),
        json!([{"kind": "github_prs"}]),
    ] {
        let id = t.hook(&watch).await;
        assert_eq!(t.fire(&id).await, RAN, "{watch}");
        assert_eq!(t.fire(&id).await, RAN, "{watch}");
        assert_eq!(t.watch_state(&id).await["fingerprint"], Value::Null);
        exec(&t.pool, "UPDATE hooks SET is_enabled = false").await;
    }

    let id = t.hook(&json!([{"kind": "tasks"}])).await;
    // An older run that ends while a newer one is in flight records nothing.
    *t.during.lock().unwrap() = Some(format!(
        "UPDATE hooks SET trigger_config = jsonb_set(trigger_config, '{{watchState,runId}}', '\"newer\"') WHERE id = '{id}'"
    ));
    assert_eq!(t.fire(&id).await, RAN);
    let state = t.watch_state(&id).await;
    assert_eq!(
        (&state["outcome"], &state["runId"]),
        (&json!("running"), &json!("newer"))
    );
    assert_eq!(t.fire(&id).await, RAN);
    assert_eq!(t.fire(&id).await, SKIPPED);

    // A hook its cooldown declines keeps its own skip, not "unchanged".
    exec(
        &t.pool,
        &format!("UPDATE hooks SET cooldown_ms = 3600000 WHERE id = '{id}'"),
    )
    .await;
    assert_eq!(t.fire(&id).await, (Outcome::NotRun, false));
    let (status, result) = t.log(&id).await.pop().unwrap();
    assert_eq!(status, "skipped");
    assert_ne!(result["reason"], "unchanged");
    assert_eq!(t.log(&id).await.len(), 4, "one skip is logged, not two");
    exec(&t.pool, "UPDATE hooks SET cooldown_ms = NULL").await;
    assert_eq!(t.fire(&id).await, SKIPPED);

    // A failed run is never a baseline: the next one runs although nothing
    // changed.
    exec(&t.pool, "UPDATE tasks SET title = title; INSERT INTO tasks (user_id, title) SELECT id, 'new' FROM users; UPDATE model_config SET is_enabled = false").await;
    let (outcome, _) = t.fire(&id).await;
    assert_ne!(outcome, Outcome::Skipped);
    let state = t.watch_state(&id).await;
    assert_ne!(state["outcome"], "success");
    assert_eq!(state["fingerprint"], Value::Null);
    let later = Utc::now() + chrono::Duration::minutes(20);
    let (outcome, _) = t.fire_at(&id, later).await;
    assert_ne!(outcome, Outcome::Skipped);
}

/// The guard refuses private addresses, so the page is served on a bridge
/// in a public range.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watched_page_is_compared_by_its_article_text() {
    let t = install().await;
    let net = common::PublicNet::create(241);
    let article = Arc::new(Mutex::new("All systems work."));
    let (text, hits) = (Arc::clone(&article), Arc::new(AtomicUsize::new(0)));
    let app = Router::new().fallback(move || {
        let (text, n) = (*text.lock().unwrap(), hits.fetch_add(1, Ordering::SeqCst));
        async move {
            axum::response::Html(format!(
                "<html><head><title>Status</title><script nonce=\"{n}\">let n = {n};</script></head>
                 <body><article><h1>Status</h1><p>{text}</p></article></body></html>"
            ))
        }
    });
    let listener = tokio::net::TcpListener::bind((net.gateway, 0))
        .await
        .unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let id = t.hook(&json!([{"kind": "url", "url": url}])).await;
    assert_eq!(t.fire(&id).await, RAN);
    // Another nonce on every request is not a change.
    assert_eq!(t.fire(&id).await, SKIPPED);
    *article.lock().unwrap() = "One system is down.";
    assert_eq!(t.fire(&id).await, RAN);
    assert_eq!(t.fire(&id).await, SKIPPED);
}

impl Install {
    /// Titles of the hook's notifications, oldest first.
    async fn notices(&self, id: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT title FROM notifications WHERE metadata->>'hookId' = $1 ORDER BY created_at",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn problem(&self, id: &str) -> Option<String> {
        sqlx::query_scalar(
            "SELECT (trigger_config->'runState'->'problem')::text FROM hooks WHERE id = $1::uuid",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn set(&self, id: &str, column: &str, patch: &Value) {
        exec(
            &self.pool,
            &format!("UPDATE hooks SET {column} = {column} || '{patch}'::jsonb WHERE id = '{id}'"),
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_decides_by_its_exit_code_with_the_owners_permissions() {
    let t = install().await;
    let now = Utc::now();
    let later = |minutes| now + chrono::Duration::minutes(minutes);
    let command = |c: &str| json!({"watch": [{"kind": "command", "command": c}]});
    let id = t.hook(&json!([])).await;
    // A command the owner may not run, then one that does not exist: neither
    // says anything about the task, so the schedule runs. The owner hears of
    // it once, when it lasts.
    t.set(&id, "trigger_config", &command("forbidden thing"))
        .await;
    assert_eq!(t.fire_at(&id, later(0)).await, RAN);
    let problem = t.problem(&id).await.unwrap();
    assert!(!problem.contains("exit code"), "never started: {problem}");
    t.set(
        &id,
        "trigger_config",
        &command("no-such-program-here || exit 127"),
    )
    .await;
    assert_eq!(t.fire_at(&id, later(5)).await, RAN);
    let problem = t.problem(&id).await.unwrap();
    assert!(problem.contains("exit code 127"), "{problem}");
    assert!(t.notices(&id).await.is_empty());
    assert_eq!(t.fire_at(&id, later(11)).await, RAN);
    assert_eq!(t.fire_at(&id, later(30)).await, RAN);
    assert_eq!(
        t.notices(&id).await,
        ["Scheduled task \"w\" cannot check what it watches"]
    );

    t.set(&id, "trigger_config", &command("test -s todo.txt && true"))
        .await;
    assert_eq!(t.fire_at(&id, later(31)).await, SKIPPED);
    let (_, result) = t.log(&id).await.pop().unwrap();
    assert_eq!(result["skipped"], "precheck", "{result}");
    assert_eq!(result["exitCode"], 1);
    std::fs::write(t.files.join("todo.txt"), "x").unwrap();
    // Exit 0 runs every time: a command alone has nothing to compare.
    assert_eq!(t.fire_at(&id, later(32)).await, RAN);
    assert_eq!(t.fire_at(&id, later(33)).await, RAN);
    assert_eq!(t.problem(&id).await, None, "over and forgotten");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_runs_pause_and_a_limit_applies_only_when_set() {
    let t = install().await;
    let now = Utc::now();
    let later = |minutes| now + chrono::Duration::minutes(minutes);
    let id = t.hook(&json!([])).await;
    *t.says.lock().unwrap() = "I looked.\nTASK_FAILED: the server did not answer";
    assert_eq!(t.fire_at(&id, later(0)).await, (Outcome::Failed, true));
    assert!(t.prompts.lock().unwrap().contains("SCHEDULED RUN"));
    let (status, result) = t.log(&id).await.pop().unwrap();
    assert_eq!(
        (status.as_str(), &result["response"]),
        ("error", &json!("I looked."))
    );
    // Paused for 15 minutes, then 30.
    assert_eq!(t.fire_at(&id, later(5)).await, SKIPPED);
    assert_eq!(t.fire_at(&id, later(10)).await, SKIPPED);
    let log = t.log(&id).await;
    assert_eq!(log.len(), 2, "the pause is logged once: {log:?}");
    assert_eq!(log[1].1["skipped"], "backoff");
    assert_eq!(t.fire_at(&id, later(16)).await, (Outcome::Failed, true));
    assert_eq!(t.fire_at(&id, later(45)).await, SKIPPED);
    assert_eq!(t.notices(&id).await.len(), 1, "one notice per streak");
    // An edit of what it does ends the pause at once.
    *t.says.lock().unwrap() = "All good.";
    t.set(
        &id,
        "action_config",
        &json!({"agentPrompt": "Try the other server"}),
    )
    .await;
    assert_eq!(t.fire_at(&id, later(46)).await, RAN);
    // A success ends the streak, and without a limit it runs at full pace.
    for minute in 47..50 {
        assert_eq!(t.fire_at(&id, later(minute)).await, RAN);
    }

    t.set(&id, "trigger_config", &json!({"maxRunsPerDay": 7}))
        .await;
    assert_eq!(t.fire_at(&id, later(50)).await, RAN);
    assert_eq!(t.fire_at(&id, later(51)).await, SKIPPED);
    assert_eq!(t.log(&id).await.pop().unwrap().1["skipped"], "daily_limit");
    assert_eq!(t.fire_at(&id, later(60 * 25)).await, RAN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_ends_quietly_only_where_the_owner_allows_it() {
    let t = install().await;
    let id = t.hook(&json!([])).await;
    *t.says.lock().unwrap() = "NO_UPDATE";
    assert_eq!(t.fire(&id).await, RAN);
    assert!(!t.prompts.lock().unwrap().contains("NO_UPDATE"));
    let (_, result) = t.log(&id).await.pop().unwrap();
    // Kept as the answer it is, footer included.
    assert!(
        result["response"]
            .as_str()
            .unwrap()
            .starts_with("NO_UPDATE")
    );
    assert_eq!(result["noUpdate"], Value::Null);

    t.set(&id, "action_config", &json!({"quietWhenNothingNew": true}))
        .await;
    assert_eq!(t.fire(&id).await, RAN);
    assert!(t.prompts.lock().unwrap().contains("NO_UPDATE"));
    // The note is for the model only: it neither routes the turn nor stays in
    // the session.
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE content LIKE '%SCHEDULED RUN%'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(kept, 0);
    let (status, result) = t.log(&id).await.pop().unwrap();
    assert_eq!(status, "success");
    assert_eq!(
        (&result["response"], &result["noUpdate"]),
        (&json!(""), &json!(true))
    );
}
