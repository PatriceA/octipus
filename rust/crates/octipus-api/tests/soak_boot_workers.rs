//! The boot background workers of Node's `src/index.ts` that the Phase 6
//! soak found missing in `octipus serve` ([`boot_workers`]): the job
//! recovery, the stale role-turn leases, the index catch-up, the daily
//! learning maintenance and the deferred pipeline wake-ups. One test each,
//! against Node's rows. Each test runs in its own process (nextest), so the
//! in-memory "already waking" set starts empty like Node's.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::common;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;

use octipus_api::pipeline::Native;
use octipus_api::{AppState, boot_workers, cron};
use sqlx::PgPool;

const USER: &str = "6a2f0e1a-3c43-4f7e-9d1b-1c4f6b2a9e82";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn one(pool: &PgPool, sql: &str) -> String {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn user(pool: &PgPool) {
    exec(
        pool,
        &format!("INSERT INTO users (id, username) VALUES ('{USER}', 'boot')"),
    )
    .await;
}

fn state(pool: &PgPool) -> Arc<AppState> {
    Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )))
}

async fn document(pool: &PgPool, id: &str, status: &str, text: Option<&str>) {
    sqlx::query(
        "INSERT INTO documents (id, user_id, filename, original_name, mime_type, size, storage_path, status, ocr_text)
         VALUES ($1::uuid, $2, 'f.txt', 'f.txt', 'text/plain', 1, '/x/f.txt', $3::document_status, $4)",
    )
    .bind(id)
    .bind(USER)
    .bind(status)
    .bind(text)
    .execute(pool)
    .await
    .unwrap();
}

async fn job(pool: &PgPool, kind: &str, status: &str, doc: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO background_jobs (kind, status, user_id, title, payload)
         VALUES ($1, $2, $3::uuid, 't', jsonb_build_object('documentId', $4::text)) RETURNING id::text",
    )
    .bind(kind)
    .bind(status)
    .bind(USER)
    .bind(doc)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `recoverBackgroundJobs`: `running` → `interrupted` with Node's error and
/// a finish time; the document of an interrupted document job → `failed`
/// with `{error}`; `queued` jobs and their documents untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_interrupts_running_jobs_and_fails_their_documents() {
    let (_pg, _url, pool) = common::start_pg().await;
    user(&pool).await;
    let (cut, waiting, done) = (
        "11111111-1111-4111-8111-111111111111",
        "22222222-2222-4222-8222-222222222222",
        "33333333-3333-4333-8333-333333333333",
    );
    document(&pool, cut, "processing", None).await;
    document(&pool, waiting, "queued", None).await;
    document(&pool, done, "completed", Some("x")).await;
    let running = job(&pool, "document", "running", cut).await;
    let queued = job(&pool, "document", "queued", waiting).await;
    let other = job(&pool, "plugin", "running", done).await;

    assert_eq!(
        boot_workers::recover_background_jobs(&pool).await.unwrap(),
        2
    );

    for id in [&running, &other] {
        let row = one(
            &pool,
            &format!("SELECT status || '|' || error || '|' || (finished_at IS NOT NULL) FROM background_jobs WHERE id = '{id}'"),
        )
        .await;
        assert_eq!(row, "interrupted|Interrupted by a restart|true");
    }
    let q = one(
        &pool,
        &format!("SELECT status FROM background_jobs WHERE id = '{queued}'"),
    )
    .await;
    assert_eq!(q, "queued");
    let d = one(
        &pool,
        &format!("SELECT status::text || '|' || metadata::text FROM documents WHERE id = '{cut}'"),
    )
    .await;
    assert_eq!(d, r#"failed|{"error": "Interrupted by a restart"}"#);
    let w = one(
        &pool,
        &format!("SELECT status::text FROM documents WHERE id = '{waiting}'"),
    )
    .await;
    assert_eq!(
        w, "queued",
        "a queued job's document is the worker's to drain"
    );
    // The plugin job's payload names a completed document: no repair.
    let c = one(
        &pool,
        &format!("SELECT status::text FROM documents WHERE id = '{done}'"),
    )
    .await;
    assert_eq!(c, "completed");
    assert_eq!(
        boot_workers::recover_background_jobs(&pool).await.unwrap(),
        0
    );
}

/// `clearStaleRoleTurnLeases`: with `all` every heartbeat lease goes (other
/// trigger config kept); without `all` and without `OCTIPUS_INSTANCE_ID`
/// nothing is touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_role_turn_leases_are_cleared_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    user(&pool).await;
    let lease = r#"{"role":"coder","heartbeatInFlightUntil":"2099-01-01T00:00:00.000Z","heartbeatInFlightToken":"~host:x|boot|r"}"#;
    for (name, trigger) in [("hb", "heartbeat"), ("sched", "schedule")] {
        sqlx::query(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config)
             VALUES ($1::uuid, $2, $3::trigger_type, $4::jsonb, 'notify'::action_type, '{}'::jsonb)",
        )
        .bind(USER)
        .bind(name)
        .bind(trigger)
        .bind(lease)
        .execute(&pool)
        .await
        .unwrap();
    }
    let hb = "SELECT trigger_config::text FROM hooks WHERE name = 'hb'";
    assert_eq!(
        cron::heartbeat::clear_stale_role_turn_leases(&pool, false)
            .await
            .unwrap(),
        0
    );
    assert!(one(&pool, hb).await.contains("heartbeatInFlightToken"));
    assert_eq!(
        cron::heartbeat::clear_stale_role_turn_leases(&pool, true)
            .await
            .unwrap(),
        1
    );
    assert_eq!(one(&pool, hb).await, r#"{"role": "coder"}"#);
    let sched = one(
        &pool,
        "SELECT trigger_config::text FROM hooks WHERE name = 'sched'",
    )
    .await;
    assert!(
        sched.contains("heartbeatInFlightToken"),
        "only heartbeat hooks"
    );
}

/// `runIndexBacklog`: nothing while no embedding model is bound; then a
/// vanished source is dropped, a failed document dropped, and a document
/// still processing kept with `attempts + 1` and its error, tried once per
/// run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn index_backlog_catch_up_drops_and_retries_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    user(&pool).await;
    let (pending, failed) = (
        "44444444-4444-4444-8444-444444444444",
        "55555555-5555-4555-8555-555555555555",
    );
    document(&pool, pending, "processing", None).await;
    document(&pool, failed, "failed", None).await;
    for (kind, source) in [
        ("document", pending),
        ("document", failed),
        ("document", "66666666-6666-4666-8666-666666666666"),
        ("note", "77777777-7777-4777-8777-777777777777"),
        ("repo", "88888888-8888-4888-8888-888888888888"),
    ] {
        sqlx::query(
            "INSERT INTO index_backlog (kind, source_id, owner_user_id) VALUES ($1, $2, $3::uuid)",
        )
        .bind(kind)
        .bind(source)
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    }
    let off = boot_workers::run_index_backlog(&pool, 25).await.unwrap();
    assert_eq!(off, boot_workers::BacklogTotals::default());
    exec(
        &pool,
        "INSERT INTO model_config (name, provider, model_id, is_enabled, topics)
         VALUES ('emb', 'ollama', 'nomic-embed-text', true, ARRAY['embedding'])",
    )
    .await;
    let on = boot_workers::run_index_backlog(&pool, 25).await.unwrap();
    assert_eq!(
        on,
        boot_workers::BacklogTotals {
            indexed: 0,
            dropped: 4,
            failed: 1,
            refused: 0
        }
    );
    let left = one(
        &pool,
        "SELECT string_agg(source_id || '|' || attempts || '|' || last_error, ',') FROM index_backlog",
    )
    .await;
    assert_eq!(left, format!("{pending}|1|document not processed yet"));
}

/// `runDailyLearningMaintenance` + `runSkillCurator`: the 24 h claim in
/// `kv_store` (a non-number counts as never run), the curator archiving a
/// skill unused for over 90 days and only flagging one unused for 40, and
/// the finished run recorded so the next claim within 24 h refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daily_learning_maintenance_claims_curates_and_records() {
    let (_pg, _url, pool) = common::start_pg().await;
    user(&pool).await;
    let st = state(&pool);
    exec(
        &pool,
        "INSERT INTO skills (id, name, description, last_used_at, created_at) VALUES
           (gen_random_uuid()::text, 'old', 'd', now() - interval '100 days', now() - interval '200 days'),
           (gen_random_uuid()::text, 'idle', 'd', now() - interval '40 days', now() - interval '200 days'),
           (gen_random_uuid()::text, 'fresh', 'd', now(), now() - interval '200 days');
         INSERT INTO kv_store (key, value) VALUES ('learning:maintenance:last-run', 'hand-edited')",
    )
    .await;
    let now = chrono::Utc::now().timestamp_millis();
    let ran = boot_workers::run_daily_learning_maintenance(&st, now)
        .await
        .unwrap()
        .expect("a non-number counts as never run");
    assert_eq!(ran.curator, Some((1, 1)));
    let archived = one(
        &pool,
        "SELECT string_agg(name || '|' || curation_notes, ',') FROM skills WHERE archived_at IS NOT NULL",
    )
    .await;
    assert!(
        archived.starts_with("old|auto-curator: unused for >90 days (last_used_at="),
        "{archived}"
    );
    let stored: i64 = one(
        &pool,
        "SELECT value FROM kv_store WHERE key = 'learning:maintenance:last-run'",
    )
    .await
    .parse()
    .unwrap();
    assert!(stored >= now, "the finished run is recorded");
    assert!(
        boot_workers::run_daily_learning_maintenance(&st, now + 3_600_000)
            .await
            .unwrap()
            .is_none(),
        "once per 24 h"
    );
}

/// `wakeDeferredPipelines`: a paused run whose `resumeAfter` passed is
/// resumed; a resume that fails records `deferredWakeError` (here: no agent
/// runtime), after which the sweep leaves it alone; a run deferred into the
/// future is not touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_pipelines_wake_and_record_a_failed_wake() {
    let (_pg, _url, pool) = common::start_pg().await;
    user(&pool).await;
    let st = state(&pool);
    let session: String = sqlx::query_scalar(
        "INSERT INTO sessions (user_id, channel_type, channel_id) VALUES ($1::uuid, 'webchat', 'c') RETURNING id::text",
    )
    .bind(USER)
    .fetch_one(&pool)
    .await
    .unwrap();
    for (title, after) in [
        ("due", "2020-01-01T00:00:00.000Z"),
        ("later", "2099-01-01T00:00:00.000Z"),
        ("item", "2099-01-01T00:00:00.000Z"),
    ] {
        sqlx::query(
            "INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status, metadata)
             VALUES ('root', $1::uuid, $2::uuid, $3, 'development', 'paused', jsonb_build_object('resumeAfter', $4::text))",
        )
        .bind(&session)
        .bind(USER)
        .bind(title)
        .bind(after)
        .execute(&pool)
        .await
        .unwrap();
    }
    // #7: "item" waits on a later run-level time, but one of its items'
    // own deferrals has passed: it wakes too.
    sqlx::query(
        "INSERT INTO plan_items (pipeline_id, ordinal, title, lane)
         SELECT id, 0, 'deferred item', '{\"block\": {\"kind\": \"deferred\", \"until\": \"2020-06-01T00:00:00.000Z\"}}'::jsonb
           FROM pipelines WHERE title = 'item'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let started = boot_workers::wake_deferred_pipelines(&st).await.unwrap();
    assert_eq!(started.len(), 2, "the due run and the run with a due item");
    for h in started {
        h.await.unwrap();
    }
    let due = one(
        &pool,
        "SELECT status || '|' || (metadata->>'deferredWakeError') FROM pipelines WHERE title = 'due'",
    )
    .await;
    assert_eq!(due, "paused|Error: agent runtime not ready");
    let later = one(
        &pool,
        "SELECT metadata::text FROM pipelines WHERE title = 'later'",
    )
    .await;
    assert!(!later.contains("deferredWakeError"));
    assert!(
        boot_workers::wake_deferred_pipelines(&st)
            .await
            .unwrap()
            .is_empty(),
        "a recorded wake failure waits for inspection"
    );
}

/// Node's DB-affecting boot one-shots ([`boot_workers::boot`]) in one pass:
/// orphaned permission requests expired, `running` agents failed as stale,
/// agent events older than a day deleted, the capability probe persisted,
/// the MCP bootstrap token minted, running jobs interrupted, terminal
/// `task_state` rows of deleted sessions reaped, heartbeat leases cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boot_one_shots_write_nodes_rows() {
    let (_pg, _url, pool) = common::start_pg().await;
    exec(
        &pool,
        &format!("INSERT INTO users (id, username, is_admin) VALUES ('{USER}', 'boot', true)"),
    )
    .await;
    let st = state(&pool);
    let session = "99999999-9999-4999-8999-999999999999";
    let branch = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let gone = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    exec(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{session}', '{USER}', 'webchat', 'c');
             INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{branch}', '{USER}', 'webchat', 'b');
             INSERT INTO messages (session_id, role, content, agent_id, created_at)
               VALUES ('{branch}', 'user', 'ask', 'live', now() - interval '1 hour');
             INSERT INTO agents (id, session_id, user_id, status) VALUES
               ('live', '{session}', '{USER}', 'running'), ('over', '{session}', '{USER}', 'completed'),
               ('quiet', '{session}', '{USER}', 'running'), ('told', '{session}', '{USER}', 'running');
             INSERT INTO messages (session_id, role, content, agent_id, metadata) VALUES
               ('{session}', 'user', 'ask', 'live', '{{\"sessionGeneration\":\"g\"}}'),
               ('{session}', 'assistant', 'so far', 'live', '{{\"kind\":\"progress\"}}'),
               ('{session}', 'user', 'private', 'quiet', '{{\"visibility\":\"internal\"}}'),
               ('{session}', 'user', 'ask', 'told', '{{}}'),
               ('{session}', 'assistant', 'answer', 'told', '{{}}');
             INSERT INTO agent_events (agent_id, session_id, type, created_at) VALUES
               ('live', '{session}', 'thought', now() - interval '25 hours'),
               ('live', '{session}', 'thought', now() - interval '1 hour');
             INSERT INTO permission_requests (user_id, agent_id, skill_id, action, context)
               VALUES ('{USER}', 'live', 'shell', 'execute', '{{}}'::jsonb);
             INSERT INTO task_state (session_id, user_id, owner_agent, task_kind, status) VALUES
               ('{gone}', '{USER}', 'a', 'k', 'done'), ('{gone}', '{USER}', 'a', 'k', 'running'),
               ('{session}', '{USER}', 'a', 'k', 'done');
             INSERT INTO background_jobs (kind, status, user_id, title, payload)
               VALUES ('plugin', 'running', '{USER}', 't', '{{}}'::jsonb);"
        ),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join(".octipus").join("mcp-token");

    boot_workers::boot(&st, true, &token).await;

    let agents = one(&pool, "SELECT string_agg(id || '|' || status::text || '|' || coalesce(error, ''), ',' ORDER BY id) FROM agents").await;
    assert_eq!(
        agents,
        "live|failed|Stale: backend restarted while agent was running,over|completed|,\
         quiet|failed|Stale: backend restarted while agent was running,\
         told|failed|Stale: backend restarted while agent was running"
    );
    // Only the visible turn without an answer gets one, in its conversation.
    let told = one(&pool, "SELECT string_agg(session_id || '|' || agent_id || '|' || (metadata->>'sessionGeneration') || '|' || left(content, 21), ',') FROM messages WHERE metadata->>'interrupted' = 'true'").await;
    assert_eq!(told, format!("{session}|live|g|Octipus was restarted"));
    let events = one(&pool, "SELECT count(*)::text FROM agent_events").await;
    assert_eq!(events, "1", "events older than a day go");
    let request = one(&pool, "SELECT status FROM permission_requests").await;
    assert_eq!(request, "expired");
    let tasks = one(
        &pool,
        "SELECT string_agg(session_id::text || '|' || status, ',' ORDER BY session_id, status) FROM task_state",
    )
    .await;
    assert_eq!(tasks, format!("{session}|done,{gone}|running"));
    let job = one(&pool, "SELECT status FROM background_jobs").await;
    assert_eq!(job, "interrupted");
    let probed = one(&pool, "SELECT (count(*) > 0)::text FROM capabilities").await;
    assert_eq!(probed, "true", "probeAll persisted its rows");
    let minted = one(
        &pool,
        "SELECT name || '|' || prefix || '|' || cardinality(scopes) || '|' || (expires_at IS NULL) || '|' || (metadata->>'purpose')
           FROM api_tokens WHERE revoked_at IS NULL",
    )
    .await;
    let plaintext = std::fs::read_to_string(&token).unwrap();
    assert_eq!(
        minted,
        format!(
            "mcp-bootstrap|{}|0|true|mcp-bootstrap",
            &plaintext.trim()[..12]
        )
    );
    let audited = one(
        &pool,
        "SELECT count(*)::text FROM audit_log WHERE action = 'credential_created'",
    )
    .await;
    assert_eq!(audited, "1");
}

/// `ensureMcpBootstrapToken`: a file naming a live token keeps it; a lost
/// file revokes the admin's `mcp-bootstrap` rows and mints a fresh one; no
/// active admin, no token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_bootstrap_token_is_kept_or_rotated_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp-token");
    user(&pool).await;
    assert!(
        !boot_workers::ensure_mcp_bootstrap_token(&pool, &path)
            .await
            .unwrap(),
        "no admin"
    );
    exec(
        &pool,
        &format!("UPDATE users SET is_admin = true WHERE id = '{USER}'"),
    )
    .await;
    assert!(
        boot_workers::ensure_mcp_bootstrap_token(&pool, &path)
            .await
            .unwrap()
    );
    let first = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !boot_workers::ensure_mcp_bootstrap_token(&pool, &path)
            .await
            .unwrap(),
        "kept"
    );
    std::fs::remove_file(&path).unwrap();
    assert!(
        boot_workers::ensure_mcp_bootstrap_token(&pool, &path)
            .await
            .unwrap(),
        "rotated"
    );
    assert_ne!(std::fs::read_to_string(&path).unwrap(), first);
    let rows = one(
        &pool,
        "SELECT count(*) FILTER (WHERE revoked_at IS NULL) || '|' || count(*) FROM api_tokens WHERE name = 'mcp-bootstrap'",
    )
    .await;
    assert_eq!(rows, "1|2");
}

/// First boot (`src/index.ts`): `migrateEnvToDb` moves set registry
/// variables into `settings`, `bootstrapDefaultModel` seeds one default row
/// bound to every text topic with its key in the system vault, the voice lane
/// migration and the artifact token secret leave their rows (no SDK sidecar
/// in the test's directory); a second boot
/// changes none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_boot_writes_settings_and_the_bootstrap_model_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    let env = HashMap::from(
        [
            ("MASTER_KEY", "test-only-master-key-0123456789abcdef"),
            ("BOOTSTRAP_PROVIDER", " custom-openai "),
            ("BOOTSTRAP_MODEL", "fake-model"),
            ("BOOTSTRAP_API_KEY", "fake-key"),
            ("BOOTSTRAP_BASE_URL", "http://127.0.0.1:9/v1"),
            ("RATE_LIMIT_MAX", "1000000"),
            ("LOG_LEVEL", "warn"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let st = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    );
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("mcp-token");
    for _ in 0..2 {
        boot_workers::boot(&st, true, &token).await;
    }
    let model = one(
        &pool,
        "SELECT string_agg(name || '|' || provider || '|' || model_id || '|' || coalesce(endpoint, '') || '|'
           || coalesce(api_key_ref, '') || '|' || array_to_string(topics, ',') || '|' || (topic_roles->>'build')
           || '|' || is_enabled || '|' || is_default, ',') FROM model_config",
    )
    .await;
    assert_eq!(
        model,
        "custom-openai fake-model|custom-openai|fake-model|http://127.0.0.1:9/v1|custom-openai_api_key|build,everyday,verify,research,background|primary|true|true"
    );
    let vault = one(
        &pool,
        "SELECT string_agg(name || '|' || array_to_string(tags, ','), ',') FROM vault WHERE scope = 'system'",
    )
    .await;
    assert_eq!(vault, "custom-openai_api_key|bootstrap,custom-openai");
    let settings = one(
        &pool,
        "SELECT string_agg(key || '=' || CASE WHEN key LIKE '\\_system.%' OR key LIKE 'artifacts.%' THEN '*' ELSE value END
           || '@' || updated_by, ',' ORDER BY key COLLATE \"C\") FROM settings",
    )
    .await;
    assert_eq!(
        settings,
        "_system.envMigrated=*@system,_system.voiceLanesMigrated=*@system,api.rateLimitMax=1000000@system,\
         artifacts.tokenSecret=*@system:bootstrap,logging.level=warn@system"
    );
}

/// The first-boot artifact signing key is stored, but never published on
/// `settings:changed` nor put in the shared `kv_store` cache: the event
/// names only the key, so listeners re-read the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_signing_key_is_stored_but_never_published_or_cached() {
    let (_pg, _url, pool) = common::start_pg().await;
    let mut sub = octipus_db::pubsub::Subscriber::connect(&pool)
        .await
        .unwrap();
    sub.subscribe("settings:changed").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    boot_workers::boot(&state(&pool), true, &dir.path().join("mcp-token")).await;

    let secret = one(
        &pool,
        "SELECT value FROM settings WHERE key = 'artifacts.tokenSecret'",
    )
    .await;
    assert_eq!(secret.len(), 64);
    assert!(secret.bytes().all(|b| b.is_ascii_hexdigit()));

    let mut events = Vec::new();
    while let Ok(Ok((_, message))) =
        tokio::time::timeout(std::time::Duration::from_secs(2), sub.recv()).await
    {
        events.push(message);
    }
    assert!(
        events.iter().all(|e| !e.to_string().contains(&secret)),
        "{events:?}"
    );
    let key_events: Vec<_> = events
        .iter()
        .filter(|e| e["key"] == "artifacts.tokenSecret")
        .collect();
    assert_eq!(
        key_events,
        [&serde_json::json!({"key": "artifacts.tokenSecret", "updatedBy": "system:bootstrap"})]
    );
    let cached: i64 =
        sqlx::query_scalar("SELECT count(*) FROM kv_store WHERE strpos(value, $1) > 0")
            .bind(&secret)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cached, 0);
}
