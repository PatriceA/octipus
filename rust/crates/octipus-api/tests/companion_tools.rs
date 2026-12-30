//! The `companion` tool group beyond its four reads: an owner turn's goal,
//! session and instruction writes record the owner's quoted basis; a
//! supervisor turn passes `mutationService`'s checks and its actions carry
//! the authority they were queued under; session discovery is for owner
//! turns only and carries the session's labels. Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::sync::Arc;

use octipus_api::AppState;
use octipus_api::pipeline::Native;
use octipus_api::turn_tools::{AgentRef, Turn, executor};
use serde_json::{Value, json};
use sqlx::PgPool;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const CHAT: &str = "cccccccc-0000-4000-8000-000000000001";
const OTHER: &str = "cccccccc-0000-4000-8000-000000000003";
const ASKED: &str = "Please create a goal to ship the release notes tonight";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn seed(pool: &PgPool, root: &std::path::Path) {
    sql(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title) VALUES
               ('{CHAT}', '{ALICE}', '{WS}', 'webchat', 'c1', 'chat', 'Owner chat'),
               ('{OTHER}', '{ALICE}', '{WS}', 'webchat', 'c3', 'chat', 'Life2 notes');
             INSERT INTO messages (session_id, role, content) VALUES ('{CHAT}', 'user', '{ASKED}');
             INSERT INTO settings (key, value, value_type, category) VALUES
               ('workspace.rootPath', '{}', 'string', 'test'),
               ('permissions.rules', '{{\"allow\": [\"companion(*)\"]}}', 'json', 'test');",
            root.to_string_lossy()
        ),
    )
    .await;
}

fn turn(session: &str, trigger: &str) -> Turn {
    Turn {
        agent: AgentRef::Fixed("agent-1".into()),
        user_id: ALICE.into(),
        session_id: session.into(),
        workspace_id: Some(WS.into()),
        role: "general".into(),
        root: false,
        topic: Some("general".into()),
        model_name: None,
        funding: Some("own".into()),
        trigger: trigger.into(),
        asked: octipus_api::turn_tools::Asked::Nobody,
        companion_revision: None,
    }
}

/// A tool's result as JSON, or the refusal text.
async fn run(
    state: &Arc<AppState>,
    session: &str,
    trigger: &str,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let tool = executor(state, turn(session, trigger)).await.unwrap();
    let out = tool(name, args)
        .unwrap_or_else(|| panic!("{name} is not served"))
        .await?;
    Ok(serde_json::from_str(&out).unwrap_or(Value::String(out)))
}

/// A fresh Companion controller session: a plain refusal journals an unknown
/// outcome against its session (as Node), which blocks that session's next write.
async fn controller(pool: &PgPool, n: u8) -> String {
    let id = format!("cccccccc-0000-4000-8000-0000000001{n:02}");
    sql(pool, &format!("INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, context) VALUES
        ('{id}', '{ALICE}', '{WS}', 'webchat', 'sup{n}', 'chat', '{{\"companionSupervisor\": {{\"modelName\": \"m\"}}}}')")).await;
    id
}

fn goal_args(key: &str, quote: &str) -> Value {
    json!({
        "requestKey": key, "title": "Release notes", "request": "Ship the release notes tonight",
        "outcome": "Notes published", "acceptanceCriteria": ["Notes are live"],
        "basis": { "source": "owner_message", "quote": quote },
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_turn_writes_record_the_quoted_basis() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    seed(&pool, root.path()).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let k1 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    // A quote that is not in the owner's message is a refusal and no goal.
    let refused = run(
        &state,
        CHAT,
        "user",
        "companion__create",
        goal_args(k1, "deploy everything now please"),
    )
    .await;
    let message = refused.expect_err("an unquoted goal is refused");
    assert!(
        message.contains("not in the owner's current message"),
        "{message}"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM companion_goals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // A background turn cannot cite a chat message at all.
    let background = run(
        &state,
        CHAT,
        "schedule",
        "companion__create",
        goal_args(k1, "ship the release notes tonight"),
    )
    .await;
    assert!(
        background
            .expect_err("no chat quote")
            .contains("Background work cannot cite a chat message")
    );

    // The owner's words create the goal and are what a later goal basis quotes.
    let goal = run(
        &state,
        CHAT,
        "user",
        "companion__create",
        goal_args(k1, "create a goal to ship the release notes"),
    )
    .await
    .unwrap();
    let id = goal["id"].as_str().unwrap().to_owned();
    let inputs: Value = sqlx::query_scalar::<_, String>(
        "SELECT owner_inputs::text FROM companion_goals WHERE id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .map(|t| serde_json::from_str(&t).unwrap())
    .unwrap();
    assert_eq!(inputs[0]["origin"], "message");
    assert_eq!(inputs[0]["text"], ASKED);

    // start_session needs a basis, and the queued action records it.
    let start = json!({ "requestKey": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "expectedRevision": goal["revision"] });
    let missing = run(
        &state,
        CHAT,
        "user",
        "companion__start_session",
        json!({ "id": id, "input": start }),
    )
    .await;
    assert!(
        missing.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("basis")
    );
    let empty = run(
        &state,
        CHAT,
        "user",
        "companion__start_session",
        json!({ "id": id, "input": start, "basis": {} }),
    )
    .await;
    assert!(empty.expect_err("empty basis").contains("Give a basis"));
    let basis = json!({ "source": "goal", "quote": "ship the release notes tonight" });
    let started = run(
        &state,
        CHAT,
        "user",
        "companion__start_session",
        json!({ "id": id, "input": start, "basis": basis }),
    )
    .await
    .unwrap();
    let recorded: String =
        sqlx::query_scalar("SELECT basis->>'quote' FROM companion_actions WHERE id = $1::uuid")
            .bind(started["id"].as_str().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, "ship the release notes tonight");
    let session = started["sessionId"].as_str().unwrap().to_owned();

    let plan_request = json!({
        "requestKey": "babbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        "sessionId": session, "message": "Start the plan", "startPlanRevision": 3,
    });
    let old_basis = run(
        &state,
        CHAT,
        "user",
        "companion__message_session",
        json!({ "id": id, "input": plan_request, "basis": basis }),
    )
    .await;
    assert!(
        old_basis
            .expect_err("starting a plan needs current owner words")
            .contains("current message")
    );
    sql(
        &pool,
        &format!(
            "UPDATE sessions SET metadata = jsonb_build_object('workPlan', jsonb_build_object(
            'revision', 3, 'current', jsonb_build_object('title', 'Release notes',
              'updatedAt', '2026-01-01T00:00:00.000Z'))) WHERE id = '{session}';
         INSERT INTO messages (session_id, role, content)
           VALUES ('{CHAT}', 'user', 'Do not start the plan yet')"
        ),
    )
    .await;
    let refusal = run(
        &state,
        CHAT,
        "user",
        "companion__message_session",
        json!({ "id": id, "input": plan_request, "basis": { "source": "owner_message", "quote": "start the plan" } }),
    ).await;
    assert!(
        refusal
            .expect_err("an excerpt of a refusal is not authorization")
            .contains("explicit instruction")
    );
    sql(&pool, &format!("INSERT INTO messages (session_id, role, content) VALUES ('{CHAT}', 'user', 'Start the plan')")).await;
    let approved = run(
        &state,
        CHAT,
        "user",
        "companion__message_session",
        json!({ "id": id, "input": plan_request, "basis": { "source": "owner_message", "quote": "Start the plan" } }),
    ).await.unwrap();
    let (revision, proof): (String, String) = sqlx::query_as(
        "SELECT basis->>'startPlanRevision', basis->>'quote' FROM companion_actions WHERE id = $1::uuid",
    )
    .bind(approved["id"].as_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((revision.as_str(), proof.as_str()), ("3", "Start the plan"));
    plan_start_is_bound_to_the_owners_message(&state, &pool, &id, &session).await;
    only_the_turns_own_reply_names_a_chat(&state, &pool, &id, &session).await;

    // Continuing a paused session needs the owner's own message, not a goal quote.
    let paused = run(
        &state,
        CHAT,
        "user",
        "companion__control_session",
        json!({ "id": id, "sessionId": session, "state": "paused" }),
    )
    .await
    .unwrap();
    assert_eq!(paused["state"], "paused");
    let goal_quote = run(
        &state,
        CHAT,
        "user",
        "companion__control_session",
        json!({ "id": id, "sessionId": session, "state": "active", "basis": basis }),
    )
    .await;
    assert!(
        goal_quote
            .expect_err("owner words only")
            .contains("source \"owner_message\"")
    );
    let resumed = run(
        &state,
        CHAT,
        "schedule",
        "companion__control_session",
        json!({ "id": id, "sessionId": session, "state": "active" }),
    )
    .await
    .unwrap();
    assert!(
        resumed["error"]
            .as_str()
            .unwrap()
            .contains("Only the owner can resume"),
        "{resumed}"
    );

    // Standing instructions: the quote must be in the owner's message.
    let bad = run(
        &state,
        CHAT,
        "user",
        "companion__remember_instruction",
        json!({ "text": "ask first", "quote": "never deploy on fridays at all" }),
    )
    .await;
    assert!(
        bad.expect_err("not said")
            .contains("not in the owner's current message")
    );
    sql(&pool, &format!("INSERT INTO messages (session_id, role, content) VALUES ('{CHAT}', 'user', 'Always ask me before any deploy to production')")).await;
    let saved = run(
        &state,
        CHAT,
        "user",
        "companion__remember_instruction",
        json!({ "text": "ask before deploys", "quote": "ask me before any deploy" }),
    )
    .await
    .unwrap();
    assert_eq!(saved["state"], "active");
    let retired = run(
        &state,
        CHAT,
        "user",
        "companion__retire_instruction",
        json!({ "id": saved["id"], "quote": "ask me before any deploy" }),
    )
    .await
    .unwrap();
    assert_eq!(retired["state"], "retired");
    // Both writes are listed on the conversation, each to be taken back.
    let listed: Vec<(String, String)> = sqlx::query_as(
        "SELECT kind, summary FROM self_changes WHERE session_id::text = $1 ORDER BY created_at",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        listed,
        [
            (
                "instruction_saved",
                "Saved an instruction: ask before deploys"
            ),
            (
                "instruction_retired",
                "Removed an instruction: ask before deploys"
            ),
        ]
        .map(|(k, s)| (k.to_owned(), s.to_owned()))
    );

    pool.close().await;
    drop(pg);
}

/// A start covers the plan as it was when the owner asked, and a reply to a
/// session's notification starts that session's plan only.
async fn plan_start_is_bound_to_the_owners_message(
    state: &Arc<AppState>,
    pool: &PgPool,
    goal: &str,
    session: &str,
) {
    let start = async |key: &str| {
        run(
            state,
            CHAT,
            "user",
            "companion__message_session",
            json!({ "id": goal,
                "input": { "requestKey": key, "sessionId": session, "message": "Start the plan",
                    "startPlanRevision": 3 },
                "basis": { "source": "owner_message", "quote": "Start the plan" } }),
        )
        .await
    };
    let say = async |meta: Value| {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        sql(pool, &format!("INSERT INTO messages (session_id, role, content, agent_id, metadata) VALUES ('{CHAT}', 'user', 'Start the plan', 'agent-1', '{meta}')")).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let save_plan = async || {
        sql(pool, &format!("UPDATE sessions SET metadata = jsonb_set(metadata, '{{workPlan,current,updatedAt}}',
            to_jsonb(to_char(now() AT TIME ZONE 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))) WHERE id = '{session}'")).await;
    };

    // Saved after the owner wrote, before the model read it.
    say(json!({})).await;
    save_plan().await;
    let late = start("babbbbbb-bbbb-4bbb-8bbb-000000000001").await;
    let late = late.expect_err("a plan the owner has not seen does not start");
    assert!(late.contains("changed after"), "{late}");
    // A message that waited in a queue counts from when it was sent.
    let sent = chrono::Utc::now() - chrono::Duration::seconds(60);
    say(json!({ "sentAt": sent.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) })).await;
    let queued = start("babbbbbb-bbbb-4bbb-8bbb-000000000002").await;
    let queued = queued.expect_err("sent before the plan was saved");
    assert!(queued.contains("changed after"), "{queued}");

    // A reply to another session's notification.
    say(json!({ "replyTo": { "session": OTHER, "channel": "telegram", "chat": "42" } })).await;
    let elsewhere = start("babbbbbb-bbbb-4bbb-8bbb-000000000003").await;
    let elsewhere = elsewhere.expect_err("the reply is about another session");
    assert!(elsewhere.contains("another session"), "{elsewhere}");

    // A reply to this session's notification: it starts, and the action
    // keeps where the answer goes.
    let from = json!({ "session": session, "channel": "telegram", "chat": "42" });
    say(json!({ "replyTo": from })).await;
    let own = start("babbbbbb-bbbb-4bbb-8bbb-000000000004").await.unwrap();
    let kept: String = sqlx::query_scalar(
        "SELECT (basis->'replyTo')::text FROM companion_actions WHERE id = $1::uuid",
    )
    .bind(own["id"].as_str().unwrap_or_else(|| panic!("{own}")))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&kept).unwrap(), from);
}

/// Queued work answers into a chat when this turn was started by a reply,
/// whatever words it quotes: not for a reply saved with a goal or quoted
/// again by a later turn.
async fn only_the_turns_own_reply_names_a_chat(
    state: &Arc<AppState>,
    pool: &PgPool,
    goal: &str,
    session: &str,
) {
    let kept = async |key: &str, basis: Value| -> Option<String> {
        let action = run(
            state,
            CHAT,
            "user",
            "companion__message_session",
            json!({ "id": goal,
                "input": { "requestKey": key, "sessionId": session, "message": "Carry on" },
                "basis": basis }),
        )
        .await
        .unwrap();
        sqlx::query_scalar(
            "SELECT (basis->'replyTo')::text FROM companion_actions WHERE id = $1::uuid",
        )
        .bind(action["id"].as_str().unwrap_or_else(|| panic!("{action}")))
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let reply = json!({ "replyTo": { "session": session, "channel": "telegram", "chat": "42" } });
    let turn = async |agent: &str, content: &str, meta: &Value| {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        sql(pool, &format!("INSERT INTO messages (session_id, role, content, agent_id, metadata) VALUES ('{CHAT}', 'user', '{content}', '{agent}', '{meta}')")).await;
    };
    let goal_words = json!({ "source": "goal", "quote": "ship the release notes tonight" });
    let older_words = json!({ "source": "owner_message", "quote": "Rerun the brief please" });

    // Earlier turns were replies; this one is from the web.
    sql(pool, &format!("UPDATE messages SET agent_id = 'agent-0', metadata = '{reply}' WHERE session_id = '{CHAT}' AND content = '{ASKED}'")).await;
    turn("agent-0", "Rerun the brief please", &reply).await;
    turn("agent-1", "Thanks, carry on", &json!({})).await;
    let saved = kept("cabbbbbb-bbbb-4bbb-8bbb-000000000001", goal_words.clone()).await;
    assert_eq!(saved, None, "words saved with a goal");
    let older = kept("cabbbbbb-bbbb-4bbb-8bbb-000000000002", older_words.clone()).await;
    assert_eq!(older, None, "a reply an earlier turn was started with");

    // A one-word reply cannot be quoted, so the basis is something else.
    turn("agent-1", "yes", &reply).await;
    for (key, basis) in [
        ("cabbbbbb-bbbb-4bbb-8bbb-000000000003", goal_words),
        ("cabbbbbb-bbbb-4bbb-8bbb-000000000004", older_words),
    ] {
        let kept = kept(key, basis.clone()).await;
        let kept = kept.map(|k| serde_json::from_str::<Value>(&k).unwrap());
        assert_eq!(kept.as_ref(), Some(&reply["replyTo"]), "{basis}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn supervisor_turns_pass_the_mutation_checks_and_stamp_their_authority() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    seed(&pool, root.path()).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let gid = "77777777-7777-4777-8777-777777777777";
    sql(
        &pool,
        &format!(
            "INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria, state, owner_inputs)
               VALUES ('{gid}', '{ALICE}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active',
                 '[{{\"text\": \"Keep the release notes moving\", \"origin\": \"message\", \"at\": \"2026-01-01T00:00:00.000Z\"}}]');
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{gid}', '{OTHER}', 'work', 'owner');"
        ),
    )
    .await;
    let message = |key: &str| {
        json!({ "id": gid, "input": { "requestKey": key, "sessionId": OTHER, "message": "Run the tests again" },
                "basis": { "source": "goal", "quote": "Keep the release notes moving" } })
    };
    let k = |n: u8| format!("dddddddd-dddd-4ddd-8ddd-{n:012}");

    // Observation mode (the default) dispatches nothing.
    let observe = run(
        &state,
        &controller(&pool, 1).await,
        "schedule",
        "companion__message_session",
        message(&k(1)),
    )
    .await;
    assert!(observe.expect_err("observe").contains("observation mode"));
    sql(&pool, &format!("INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision) VALUES ('{ALICE}', '{WS}', true, 'repair', 4)")).await;

    // Background coordination cannot create goals; owner turns of the supervisor can only with a basis.
    let create = run(
        &state,
        &controller(&pool, 2).await,
        "schedule",
        "companion__create",
        goal_args(&k(2), "ship the release notes"),
    )
    .await;
    let create = create.expect_err("background create");
    assert!(create.contains("requires an owner request"), "{create}");

    // A goal quote in a background turn queues the steer under the settings' authority.
    let sup = controller(&pool, 3).await;
    let sent = run(
        &state,
        &sup,
        "schedule",
        "companion__message_session",
        message(&k(3)),
    )
    .await
    .unwrap();
    assert!(
        sent["deliveryNote"]
            .as_str()
            .is_some_and(|n| n.contains("not proof")),
        "{sent}"
    );
    let (rev, basis, settings): (Option<i64>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT authority_revision::int8, basis->>'source', authority_settings_id::text FROM companion_actions WHERE id = $1::uuid",
    )
    .bind(sent["id"].as_str().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((rev, basis.as_deref()), (Some(4), Some("goal")));
    assert!(settings.is_some());

    // The owner's pause binds background turns, and a changed quote is refused.
    let wrong = run(&state, &sup, "schedule", "companion__message_session", json!({ "id": gid,
        "input": { "requestKey": k(4), "sessionId": OTHER, "message": "x" }, "basis": { "source": "goal", "quote": "never said this" } })).await;
    assert!(
        wrong
            .expect_err("not saved")
            .contains("not in the owner's words saved with this goal")
    );
    sql(
        &pool,
        &format!("UPDATE companion_goals SET state = 'paused' WHERE id = '{gid}'"),
    )
    .await;
    let paused = run(
        &state,
        &controller(&pool, 4).await,
        "schedule",
        "companion__message_session",
        message(&k(5)),
    )
    .await;
    assert!(
        paused
            .expect_err("paused")
            .contains("automatic coordination cannot resume it")
    );
    sql(
        &pool,
        &format!("UPDATE companion_goals SET state = 'active' WHERE id = '{gid}'"),
    )
    .await;

    // Cancelling is the owner's, with a basis from this turn.
    let cancel = run(
        &state,
        &sup,
        "schedule",
        "companion__update",
        json!({ "id": gid, "input": { "expectedRevision": 0, "state": "cancelled" } }),
    )
    .await;
    assert!(
        cancel
            .expect_err("owner only")
            .contains("Only the owner can cancel or resume")
    );

    // Observe mode again: even an owner turn of the supervisor session is refused.
    sql(&pool, "UPDATE companion_settings SET autonomy = 'observe'").await;
    let again = run(
        &state,
        &controller(&pool, 5).await,
        "user",
        "companion__message_session",
        message(&k(6)),
    )
    .await;
    assert!(again.expect_err("observe").contains("observation mode"));

    // A turn that started under another settings revision is stale, before
    // any other check; one under the current revision is judged as usual.
    let current: i32 = sqlx::query_scalar("SELECT revision FROM companion_settings")
        .fetch_one(&pool)
        .await
        .unwrap();
    for (revision, expected) in [
        (i64::from(current) + 1, "stale authority"),
        (i64::from(current), "observation mode"),
    ] {
        let mut t = turn(
            &controller(&pool, 7 + u8::from(revision == i64::from(current))).await,
            "schedule",
        );
        t.companion_revision = Some(revision);
        let tool = executor(&state, t).await.unwrap();
        let out = tool("companion__message_session", message(&k(7)))
            .expect("served")
            .await;
        assert!(out.expect_err("refused").contains(expected));
    }

    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_discovery_is_for_owner_turns_and_carries_the_session_labels() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    seed(&pool, root.path()).await;
    sql(&pool, &format!("UPDATE sessions SET protection_level = 3, flow_label = '{{\"secret\": \"vault\"}}' WHERE id = '{OTHER}';
        INSERT INTO messages (session_id, role, content, created_at) VALUES
          ('{OTHER}', 'user', 'Life2 plan is ready', now() - interval '1 minute'), ('{OTHER}', 'assistant', 'Noted', now())")).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let background = run(
        &state,
        CHAT,
        "schedule",
        "companion__find_sessions",
        json!({ "query": "life2" }),
    )
    .await;
    assert!(
        background
            .expect_err("owner only")
            .contains("requires an owner-requested turn")
    );
    let found = run(
        &state,
        CHAT,
        "user",
        "companion__find_sessions",
        json!({ "query": "LIFE2" }),
    )
    .await
    .unwrap();
    assert_eq!(found["sessions"][0]["id"], OTHER);
    assert_eq!(found["hasMore"], false);
    let read = run(
        &state,
        CHAT,
        "user",
        "companion__read_session",
        json!({ "sessionId": OTHER }),
    )
    .await
    .unwrap();
    assert_eq!(read["protectionLevel"], 3);
    assert_eq!(read["messages"][0]["content"], "Life2 plan is ready");
    let label: String =
        sqlx::query_scalar("SELECT flow_label::text FROM sessions WHERE id = $1::uuid")
            .bind(CHAT)
            .fetch_one(&pool)
            .await
            .unwrap();
    let label: Value = serde_json::from_str(&label).unwrap();
    assert!(
        label["secret"].is_string() && label["private"].is_string(),
        "{label}"
    );

    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_briefing_turn_only_reads_and_may_read_the_report() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    seed(&pool, root.path()).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    // `read_only: true` on the briefing's message marks the session so.
    octipus_tools::read_only_turn::begin(CHAT);
    let write = run(
        &state,
        CHAT,
        "monitor",
        "filesystem__write_file",
        json!({ "path": "x.txt", "content": "x" }),
    )
    .await;
    assert!(write.expect_err("refused").contains("read-only turn"));
    let report = run(
        &state,
        CHAT,
        "monitor",
        "companion__report",
        json!({ "matter": "m", "impact": "high", "evidence": "e", "message": "m" }),
    )
    .await;
    assert!(report.expect_err("refused").contains("read-only turn"));
    let read = run(
        &state,
        CHAT,
        "monitor",
        "companion__read_report",
        json!({ "id": OTHER, "sessionId": OTHER }),
    )
    .await;
    let text = format!("{read:?}");
    assert!(!text.contains("read-only turn"), "{text}");
    octipus_tools::read_only_turn::end(CHAT);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_message_with_two_tasks_starts_two_threads() {
    const BOTH: &str = "Please fix the login bug and look into the slow search";
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    seed(&pool, root.path()).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let k = |n: u8| format!("dddddddd-dddd-4ddd-8ddd-{n:012}");
    let task = |n: u8, title: &str, quote: &str| {
        json!({ "requestKey": k(n), "title": title, "request": format!("{title}, nothing else"),
                "basis": { "source": "owner_message", "quote": quote } })
    };
    let login = || task(1, "Fix the login bug", "fix the login bug");
    let asked = async |n: u8| {
        let session = controller(&pool, n).await;
        sql(&pool, &format!("UPDATE sessions SET protection_level = 2 WHERE id = '{session}';
            INSERT INTO messages (session_id, role, content) VALUES ('{session}', 'user', '{BOTH}')")).await;
        session
    };
    let threads = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM companion_goals")
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    // Supervision off, then on but only observing.
    let settings = [
        None,
        Some((false, "coordinate")),
        Some((true, "observe")),
        Some((true, "coordinate")),
    ];
    for (n, setting) in (1u8..).zip(settings) {
        if let Some((enabled, autonomy)) = setting {
            sql(&pool, &format!("INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision) VALUES ('{ALICE}', '{WS}', {enabled}, '{autonomy}', 4)
                ON CONFLICT (user_id, workspace_id) DO UPDATE SET enabled = {enabled}, autonomy = '{autonomy}'")).await;
        }
        let trigger = if n == 4 { "schedule" } else { "user" };
        let refused = run(
            &state,
            &asked(n).await,
            trigger,
            "companion__start_thread",
            login(),
        )
        .await
        .expect_err("refused");
        let why = if n == 4 {
            "requires an owner request"
        } else {
            "observation mode"
        };
        assert!(refused.contains(why), "{n}: {refused}");
    }
    // Words the owner did not say now, or only saved with a goal.
    let invented = task(1, "Deploy", "deploy the search tonight");
    let refused = run(
        &state,
        &asked(5).await,
        "user",
        "companion__start_thread",
        invented,
    )
    .await;
    assert!(
        refused
            .expect_err("invented")
            .contains("not in the owner's current message")
    );
    let mut saved = login();
    saved["basis"]["source"] = json!("goal");
    let refused = run(
        &state,
        &asked(6).await,
        "user",
        "companion__start_thread",
        saved,
    )
    .await;
    assert!(
        refused
            .expect_err("saved words")
            .contains("current message")
    );
    assert_eq!(threads().await, 0);

    let sup = asked(7).await;
    let first = run(&state, &sup, "user", "companion__start_thread", login())
        .await
        .unwrap();
    let second = task(2, "Look into slow search", "look into the slow search");
    let second = run(&state, &sup, "user", "companion__start_thread", second)
        .await
        .unwrap();
    let retry = run(&state, &sup, "user", "companion__start_thread", login())
        .await
        .unwrap();
    assert_ne!(first["id"], second["id"]);
    assert_ne!(first["sessionId"], second["sessionId"]);
    assert_eq!(first, retry);
    assert!(first["deliveryNote"].is_string(), "{first}");
    assert_eq!(threads().await, 2);
    let id = first["id"].as_str().unwrap();
    let (quote, revision, level, source, said): (String, i64, i32, String, String) = sqlx::query_as(
        "SELECT a.basis->>'quote', a.authority_revision::int8, g.protection_level, g.source_session_id::text, g.owner_inputs->0->>'text'
           FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id WHERE g.id = $1::uuid",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            quote.as_str(),
            revision,
            level,
            source.as_str(),
            said.as_str()
        ),
        ("fix the login bug", 4, 2, sup.as_str(), BOTH)
    );

    // What the model reads of it, and that it cannot end it.
    let list = run(&state, &sup, "user", "companion__list", json!({}))
        .await
        .unwrap();
    assert_eq!(list[0]["kind"], "thread");
    let read = run(&state, &sup, "user", "companion__read", json!({ "id": id }))
        .await
        .unwrap();
    assert_eq!(read["goal"]["kind"], "thread");
    assert!(read["goal"].get("outcome").is_none() && read["goal"].get("criteriaCount").is_none());
    assert!(
        read["kindNote"]
            .as_str()
            .unwrap()
            .contains("only the owner")
    );
    let part = run(
        &state,
        &sup,
        "user",
        "companion__read_part",
        json!({ "id": id, "field": "outcome" }),
    )
    .await
    .unwrap();
    assert!(part["error"].is_string(), "{part}");
    let complete = json!({ "id": id, "input": { "expectedRevision": first["revision"], "state": "completed" } });
    let ended = run(&state, &sup, "user", "companion__update", complete)
        .await
        .unwrap();
    assert!(
        ended["error"]
            .as_str()
            .unwrap()
            .contains("only its owner marks it done"),
        "{ended}"
    );

    // A follow-up of a background check-in quotes the saved words.
    let follow = json!({ "id": id, "input": { "requestKey": k(3), "sessionId": first["sessionId"], "message": "Test it too" },
        "basis": { "source": "goal", "quote": "fix the login bug" } });
    let sent = run(
        &state,
        &controller(&pool, 8).await,
        "schedule",
        "companion__message_session",
        follow,
    )
    .await
    .unwrap();
    assert_eq!(sent["status"], "queued", "{sent}");

    // Cancelling needs the owner's words from this message, as for a goal.
    let cancel = |basis: Value| json!({ "id": id, "input": { "expectedRevision": first["revision"], "state": "cancelled" }, "basis": basis });
    let sup = asked(9).await;
    let unasked = cancel(json!({ "source": "owner_message", "quote": "cancel the login thread" }));
    let refused = run(&state, &sup, "user", "companion__update", unasked).await;
    assert!(
        refused
            .expect_err("unasked")
            .contains("not in the owner's current message")
    );
    let sup = controller(&pool, 10).await;
    sql(&pool, &format!("INSERT INTO messages (session_id, role, content) VALUES ('{sup}', 'user', 'Cancel the login thread')")).await;
    let asked = cancel(json!({ "source": "owner_message", "quote": "cancel the login thread" }));
    let ended = run(&state, &sup, "user", "companion__update", asked)
        .await
        .unwrap();
    assert_eq!(ended["state"], "cancelled", "{ended}");

    pool.close().await;
    drop(pg);
}

/// Companion starts work in a listed repository, also one below an additional
/// path that is a link, in the default one, or in none. A folder its owner
/// may not use is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn companion_starts_work_in_the_repository_it_names() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, real, outside) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    seed(&pool, root.path()).await;
    let folder = real.path().canonicalize().unwrap();
    let (api, web) = (folder.join("api"), folder.join("web"));
    std::fs::create_dir(&api).unwrap();
    std::fs::create_dir(&web).unwrap();
    let link = outside.path().canonicalize().unwrap().join("projects");
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    sql(
        &pool,
        &format!(
            "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.additionalPaths', '[\"{}\"]', 'json', 'test');
             INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy) VALUES ('{ALICE}', '{WS}', true, 'coordinate');
             INSERT INTO workspace_project_repos (workspace_id, root_path, is_default) VALUES ('{WS}', '{}', true), ('{WS}', '{}', false);",
            link.display(),
            api.display(),
            web.display(),
        ),
    )
    .await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let sup = async |n: u8| {
        let session = controller(&pool, n).await;
        sql(&pool, &format!("INSERT INTO messages (session_id, role, content) VALUES ('{session}', 'user', '{ASKED}')")).await;
        session
    };
    let basis = json!({ "source": "owner_message", "quote": "ship the release notes" });
    let key = |n: u8| format!("dddddddd-dddd-4ddd-8ddd-{n:012}");
    let worked = async |started: Result<Value, String>| -> Option<String> {
        let started = started.unwrap();
        let session = started["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{started}"));
        sqlx::query_scalar("SELECT context->>'projectPath' FROM sessions WHERE id::text = $1")
            .bind(session)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let shown = |p: &std::path::Path| Some(p.to_string_lossy().into_owned());
    let cases = [
        (Some(json!(web)), shown(&web)),
        (Some(json!(link.join("web"))), shown(&web)),
        (None, shown(&api)),
        (Some(Value::Null), None),
    ];
    let mut n = 0;
    for (path, wanted) in cases {
        n += 1;
        let mut args = json!({ "requestKey": key(n), "title": "Notes", "request": "Ship them", "basis": basis });
        if let Some(path) = &path {
            args["projectPath"] = path.clone();
        }
        let made = run(
            &state,
            &sup(n).await,
            "user",
            "companion__start_thread",
            args,
        )
        .await;
        assert_eq!(worked(made).await, wanted, "{path:?}");

        n += 1;
        let session = sup(n).await;
        let goal = run(
            &state,
            &session,
            "user",
            "companion__create",
            goal_args(&key(n), "ship the release notes"),
        )
        .await
        .unwrap();
        let mut input = json!({ "requestKey": key(n), "expectedRevision": goal["revision"] });
        if let Some(path) = &path {
            input["projectPath"] = path.clone();
        }
        let args = json!({ "id": goal["id"], "input": input, "basis": basis });
        let made = run(&state, &session, "user", "companion__start_session", args).await;
        assert_eq!(worked(made).await, wanted, "{path:?}");
    }
    let sessions = "SELECT count(*) FROM companion_actions";
    let before: i64 = sqlx::query_scalar(sessions).fetch_one(&pool).await.unwrap();
    for refused in [
        outside.path().to_owned(),
        folder.join("gone"),
        "/etc".into(),
    ] {
        n += 1;
        let args = json!({ "requestKey": key(n), "title": "Notes", "request": "Ship them",
                           "projectPath": refused, "basis": basis });
        let answer = run(
            &state,
            &sup(n).await,
            "user",
            "companion__start_thread",
            args,
        )
        .await;
        let answer = answer.map_or_else(|e| e, |v| v.to_string());
        assert!(answer.contains("Project folder"), "{refused:?}: {answer}");
    }
    let after: i64 = sqlx::query_scalar(sessions).fetch_one(&pool).await.unwrap();
    assert_eq!(after, before);

    // Execution environments decide instead, and a Companion that works in one
    // starts nothing outside it.
    let (home, other) = (
        outside.path().canonicalize().unwrap().join("home"),
        outside.path().canonicalize().unwrap().join("other"),
    );
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&other).unwrap();
    let environment = |id: &str, root: &std::path::Path, default: bool| {
        json!({ "id": id, "name": id, "userId": ALICE, "workspaceId": null, "backend": "host", "hostIdentity": true,
                "roots": [root], "enabled": true, "isDefault": default, "revision": 1 })
    };
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', $1, 'json', 'test')")
        .bind(json!([environment("home", &home, true), environment("other", &other, false)]).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    for (path, may) in [(&home, true), (&other, false), (&web, false)] {
        n += 1;
        let args = json!({ "requestKey": key(n), "title": "Notes", "request": "Ship them",
                           "projectPath": path, "basis": basis });
        let made = run(
            &state,
            &sup(n).await,
            "user",
            "companion__start_thread",
            args,
        )
        .await;
        if may {
            assert_eq!(worked(made).await, shown(path));
        } else {
            let answer = made.map_or_else(|e| e, |v| v.to_string());
            assert!(answer.contains("outside"), "{answer}");
        }
    }
    let last: i64 = sqlx::query_scalar(sessions).fetch_one(&pool).await.unwrap();
    assert_eq!(last, after + 1);
    pool.close().await;
    drop(pg);
}
