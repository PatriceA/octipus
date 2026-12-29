//! The Companion incident tools: reopening is an owner-turn act, a repeated
//! strategy escalates exactly once, detection is idempotent, and a
//! verification the shell policy does not allow neither runs nor moves the
//! incident. Needs Docker.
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
const AFFECTED: &str = "cccccccc-0000-4000-8000-000000000003";
const SUPERVISOR: &str = "cccccccc-0000-4000-8000-000000000101";
const GOAL: &str = "77777777-7777-4777-8777-777777777777";
const INCIDENT: &str = "88888888-8888-4888-8888-888888888888";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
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

/// A tool's result (JSON text when it parses), or the refusal text.
async fn run(
    state: &Arc<AppState>,
    session: &str,
    trigger: &str,
    name: &str,
    args: Value,
) -> Result<String, String> {
    let tool = executor(state, turn(session, trigger)).await.unwrap();
    tool(name, args)
        .unwrap_or_else(|| panic!("{name} is not served"))
        .await
}

/// A fresh supervisor session: a refusal journals an unknown outcome against
/// its session (as Node), which blocks that session's next write.
async fn supervisor(pool: &PgPool, n: u8) -> String {
    let id = format!("cccccccc-0000-4000-8000-0000000002{n:02}");
    sql(pool, &format!("INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, context) VALUES
        ('{id}', '{ALICE}', '{WS}', 'webchat', 'sup{n}', 'chat', '{{\"companionSupervisor\": {{\"modelName\": \"m\"}}}}')")).await;
    id
}

async fn incident(pool: &PgPool) -> (String, i32, String) {
    sqlx::query_as(
        "SELECT state, revision, strategies::text FROM companion_incidents WHERE id = $1::uuid",
    )
    .bind(INCIDENT)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn goal(pool: &PgPool) -> (String, i32) {
    sqlx::query_as("SELECT state, revision FROM companion_goals WHERE id = $1::uuid")
        .bind(GOAL)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incident_tools_follow_the_state_machine() {
    let (_pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    sql(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, context) VALUES
               ('{CHAT}', '{ALICE}', '{WS}', 'webchat', 'c1', 'chat', 'Owner chat', '{{}}'),
               ('{AFFECTED}', '{ALICE}', '{WS}', 'webchat', 'c3', 'chat', 'Affected', '{{}}'),
               ('{SUPERVISOR}', '{ALICE}', '{WS}', 'webchat', 'sup', 'chat', 'Supervisor', '{{\"companionSupervisor\": {{\"modelName\": \"m\"}}}}');
             INSERT INTO settings (key, value, value_type, category) VALUES
               ('workspace.rootPath', '{}', 'string', 'test'),
               ('permissions.rules', '{{\"allow\": [\"companion(*)\"]}}', 'json', 'test');
             INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision) VALUES ('{ALICE}', '{WS}', true, 'repair', 4);
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome, acceptance_criteria, state)
               VALUES ('{GOAL}', '{ALICE}', '{WS}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active');
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{GOAL}', '{AFFECTED}', 'work', 'owner');
             INSERT INTO companion_incidents (id, goal_id, session_id, fingerprint, category, summary, state, revision, attempt_limit)
               VALUES ('{INCIDENT}', '{GOAL}', '{AFFECTED}', 'execution:x:0', 'execution', 'failed', 'observed', 0, 5);",
            root.path().to_string_lossy()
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
    let args = |rev: i32, extra: Value| {
        let mut a = json!({ "id": GOAL, "incidentId": INCIDENT, "expectedRevision": rev });
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        a
    };

    // Reopening is for an owner-requested turn: a monitor or scheduled wake is refused.
    for (n, trigger) in ["monitor", "schedule"].into_iter().enumerate() {
        let sup = supervisor(&pool, u8::try_from(n).unwrap()).await;
        let reopen = args(
            0,
            json!({ "basis": { "source": "owner_message", "quote": "retry it please" } }),
        );
        let refused = run(&state, &sup, trigger, "companion__reopen_incident", reopen).await;
        let refused = refused.expect_err("background reopen");
        assert!(
            refused.contains("explicit owner retry request"),
            "{refused}"
        );
    }
    assert_eq!(incident(&pool).await.1, 0);

    // A distinct strategy is recorded; the dispatcher's authorization sees one strategy.
    let first = run(
        &state,
        SUPERVISOR,
        "schedule",
        "companion__advance_incident",
        args(0, json!({ "strategy": "Restart the worker" })),
    )
    .await
    .unwrap();
    assert!(first.contains("repairing"), "{first}");
    let (st, rev, strategies) = incident(&pool).await;
    assert_eq!((st.as_str(), rev), ("repairing", 1));
    assert_eq!(
        serde_json::from_str::<Value>(&strategies).unwrap(),
        json!(["Restart the worker"])
    );

    // A repeated strategy (any case) escalates, once: the goal needs the owner's decision and
    // a late repeat of the same call changes nothing.
    let before = goal(&pool).await;
    let repeat = run(
        &state,
        SUPERVISOR,
        "schedule",
        "companion__advance_incident",
        args(1, json!({ "strategy": "  restart the WORKER " })),
    )
    .await
    .unwrap();
    assert!(repeat.contains("escalated"), "{repeat}");
    let (st, rev, strategies) = incident(&pool).await;
    assert_eq!((st.as_str(), rev), ("escalated", 2));
    assert_eq!(
        serde_json::from_str::<Value>(&strategies).unwrap(),
        json!(["Restart the worker"])
    );
    assert_eq!(
        goal(&pool).await,
        ("needs_decision".to_owned(), before.1 + 1)
    );
    let again = run(
        &state,
        SUPERVISOR,
        "schedule",
        "companion__advance_incident",
        args(2, json!({ "strategy": "restart the worker" })),
    )
    .await
    .unwrap();
    assert!(again.contains("Incident changed or has ended"), "{again}");
    assert_eq!(
        goal(&pool).await,
        ("needs_decision".to_owned(), before.1 + 1)
    );

    // Evidence needs a fresh passing check scoped to this incident.
    let bogus = run(
        &state,
        SUPERVISOR,
        "schedule",
        "companion__advance_incident",
        args(
            2,
            json!({ "evidenceId": "99999999-9999-4999-8999-999999999999" }),
        ),
    )
    .await
    .unwrap();
    assert!(bogus.contains("Incident changed or has ended"), "{bogus}");

    // An owner turn reopens exactly one strategy, and the same turn twice reopens once.
    sql(&pool, &format!("UPDATE companion_goals SET owner_inputs = '[{{\"text\": \"please retry the failed run\", \"origin\": \"message\", \"at\": \"2026-01-01T00:00:00.000Z\"}}]' WHERE id = '{GOAL}'")).await;
    sql(&pool, &format!("INSERT INTO messages (session_id, role, content) VALUES ('{CHAT}', 'user', 'please retry the failed run')")).await;
    let reopen = args(
        2,
        json!({ "basis": { "source": "owner_message", "quote": "retry the failed run" } }),
    );
    let reopened = run(
        &state,
        CHAT,
        "user",
        "companion__reopen_incident",
        reopen.clone(),
    )
    .await
    .unwrap();
    assert!(reopened.contains("observed"), "{reopened}");
    let (st, rev, _) = incident(&pool).await;
    assert_eq!((st.as_str(), rev), ("observed", 3));
    run(&state, CHAT, "user", "companion__reopen_incident", reopen)
        .await
        .unwrap();
    assert_eq!(incident(&pool).await.1, 3);

    // Detection: an interrupted receipt is one incident, found again, not duplicated.
    sql(&pool, &format!("INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status) VALUES ('{GOAL}', gen_random_uuid(), '{AFFECTED}', 'message_session', 'm', 'unknown')")).await;
    let detect = json!({ "id": GOAL, "sessionId": AFFECTED });
    let one = run(
        &state,
        SUPERVISOR,
        "schedule",
        "companion__detect_incident",
        detect.clone(),
    )
    .await
    .unwrap();
    assert!(one.contains("unknown_outcome"), "{one}");
    run(
        &state,
        SUPERVISOR,
        "schedule",
        "companion__detect_incident",
        detect,
    )
    .await
    .unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM companion_incidents WHERE category = 'unknown_outcome'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1);

    // Verification: only the supervisor checks another session, and a shell call the policy
    // does not allow is refused before the incident moves to `verifying`.
    sql(&pool, &format!("UPDATE companion_incidents SET state = 'repairing', strategies = '[\"a\"]', revision = 7 WHERE id = '{INCIDENT}'")).await;
    let verify = json!({ "id": GOAL, "incidentId": INCIDENT, "command": "true" });
    let other = run(
        &state,
        CHAT,
        "user",
        "companion__verify_incident",
        verify.clone(),
    )
    .await;
    assert!(
        other
            .expect_err("owner agent")
            .contains("Only the supervisor")
    );
    let verifier = supervisor(&pool, 9).await;
    let asked = run(
        &state,
        &verifier,
        "schedule",
        "companion__verify_incident",
        verify,
    )
    .await;
    let asked = asked.expect_err("shell policy");
    assert!(asked.contains("Approval required"), "{asked}");
    let (st, rev, _) = incident(&pool).await;
    assert_eq!((st.as_str(), rev), ("repairing", 7));
    let evidence: i64 = sqlx::query_scalar("SELECT count(*) FROM verification_evidence")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(evidence, 0);
}
