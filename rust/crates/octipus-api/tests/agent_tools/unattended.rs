//! Turns nobody attends (a hook's, a program's): a tool set to ASK is refused
//! at once instead of waiting for an answer that cannot come, whether it is
//! native, of an MCP server or of a vendor CLI, and so is a question of the
//! agent's own or its request for a secret. An environment that lets
//! background work ask is the one exception.
use super::questions::ASKING_CLAUDE;
use super::steering::{Live, rows_with};
use super::*;
use octipus_api::{cron, schedule_actions};
use octipus_tools::mcp_client::bridge;

/// A server with one tool; `shutdown` ends it.
const MCP: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write","inputSchema":{}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"mcp-ran"}]}}\n' "$id" ;;
    *'"method":"shutdown"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; exit 0 ;;
  esac
done
"#;

/// A schedule hook that sends `prompt` through the root agent.
async fn hook(pool: &PgPool, prompt: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ($1::uuid, 'h', 'schedule', $2::jsonb, 'spawn_agent', $3::jsonb, true, now() - interval '1 minute')
         RETURNING id::text",
    )
    .bind(ALICE)
    .bind(r#"{"cronExpression":"30 9 * * *","timezone":"UTC"}"#)
    .bind(json!({"agentPrompt": prompt, "orchestrated": true}).to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Starts what is due; the runs, still going.
async fn fire(pool: &PgPool) -> Vec<tokio::task::JoinHandle<()>> {
    let env = Arc::new(octipus_core::config::Env::new());
    cron::tick(pool, &env, chrono::Utc::now())
        .await
        .unwrap()
        .into_iter()
        .map(|run| {
            tokio::spawn(async move {
                run.await.unwrap();
            })
        })
        .collect()
}

async fn finish(runs: Vec<tokio::task::JoinHandle<()>>) {
    assert_eq!(runs.len(), 1);
    for run in runs {
        tokio::time::timeout(Duration::from_mins(1), run)
            .await
            .expect("the run waits for an answer nobody can give")
            .unwrap();
    }
}

/// What the hook's last run answered.
async fn answered(pool: &PgPool, id: &str) -> String {
    let (status, result): (String, Option<String>) = sqlx::query_as(
        "SELECT status::text, result::text FROM hook_executions WHERE hook_id = $1::uuid
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(status, "success", "{result:?}");
    result.unwrap()
}

async fn questions(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM permission_requests")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn ask(pool: &PgPool, rules: &[&str]) {
    let rules = json!({"ask": rules}).to_string();
    setting(pool, "permissions.rules", &rules, "json").await;
}

/// Answers what the four calls of a run ask, in any order: yes, and no to the
/// secret.
async fn answer_all(live: &mut Live, seen: &mut Vec<Value>) {
    for _ in 0..2 {
        let asked = live.event("permission.request", seen).await;
        let request = &asked["payload"]["requestId"];
        live.send(json!({"type": "permission.respond", "requestId": request, "approved": true}))
            .await;
    }
    let mut own = 0;
    while own < 2 {
        let (_, open) = request(&live.app, "GET", "/api/chat/approvals/pending", Value::Null).await;
        for q in open["approvals"].as_array().unwrap() {
            let answer = json!({"requestId": q["requestId"], "approved": q["secret"].is_null()});
            let (status, body) = request(&live.app, "POST", "/api/chat/approve", answer).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            own += 1;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one server, every unattended way in
async fn unattended_turns_are_refused_at_once() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let calls = |n: usize| {
        json!({"when": format!("ASK-RUN-{n}"), "content": "", "tool_calls": [
            call(&format!("s{n}"), "shell__run", &json!({"command": format!("printf ran-%d {}", n + 100)})),
            call(&format!("m{n}"), "mcp__fake__write", &json!({"q": n})),
            call(&format!("a{n}"), "request_user_approval", &json!({"summary": "s", "question": "Go on?"})),
            call(&format!("k{n}"), "request_secret", &json!({"name": format!("KEY_{n}"), "reason": "for the service"})),
        ]})
    };
    let fake = Fake::start((0..6).map(calls).collect()).await;
    seed(&pool, &fake, root.path()).await;
    ask(&pool, &["shell(*)", "mcp(*)"]).await;
    // Only the full tool set has the agent's own questions.
    setting(&pool, "agent.promptTier", "full", "string").await;
    // The environment is chosen by the last run's conversation only.
    setting(
        &pool,
        "security.executionEnvironments",
        &json!([{
            "id": "asks", "name": "asks", "userId": ALICE, "workspaceId": null,
            "backend": "host", "hostIdentity": true,
            "roots": [std::fs::canonicalize(root.path()).unwrap()],
            "enabled": true, "authority": "account", "background": "ask",
            "approval": "ask", "revision": 1,
        }])
        .to_string(),
        "json",
    )
    .await;
    rows_with(&pool, bin.path(), "none", "").await;
    let server = json!({"id": "fake", "name": "Fake", "command": "sh", "args": ["-c", MCP],
        "isEnabled": true, "exposure": "direct"});
    bridge()
        .connect(server.as_object().cloned().unwrap())
        .await
        .unwrap();
    let state = Live::state(&pool);
    let mut live = Live::serve(&state).await;
    schedule_actions::bind(&state);
    live.subscribe().await;
    // What the model was told of the two calls of run `n`.
    let told = |n: usize| {
        let chats = fake.chats.lock().unwrap();
        let results = chats
            .iter()
            .map(tool_results)
            .find(|r| r.contains_key(&format!("m{n}")))
            .unwrap_or_else(|| panic!("no results of run {n}"));
        ["s", "m", "a", "k"].map(|call| results[&format!("{call}{n}")].clone())
    };

    // A hook, and the programs: an eval run, an MCP client, the OpenAI route.
    let id = hook(&pool, "ASK-RUN-0").await;
    finish(fire(&pool).await).await;
    answered(&pool, &id).await;
    for (n, path, body) in [
        (
            1,
            "/api/chat",
            json!({"message": "ASK-RUN-1", "sessionId": CHAT, "oneShot": true}),
        ),
        (
            2,
            "/api/chat",
            json!({"message": "ASK-RUN-2", "sessionId": CHAT, "channel": "mcp"}),
        ),
        (
            3,
            "/v1/chat/completions",
            json!({"messages": [{"role": "user", "content": "ASK-RUN-3"}]}),
        ),
    ] {
        let turn = request(&live.app, "POST", path, body);
        let (status, body) = tokio::time::timeout(Duration::from_mins(1), turn)
            .await
            .unwrap_or_else(|_| panic!("{path} {n} waits"));
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for n in 0..4 {
        let [shell, mcp, question, secret] = told(n);
        for own in [question, secret] {
            assert!(own.contains("Nobody can answer in this turn"), "{n}: {own}");
        }
        assert!(shell.contains("Approval required"), "{n}: {shell}");
        assert!(mcp.contains("Approval required"), "{n}: {mcp}");
    }
    assert_eq!(questions(&pool).await, 0);
    let own: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_approvals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(own, 0);
    // The ends of the programs' turns say so; clients do not announce them.
    let mut seen = Vec::new();
    live.drain(&mut seen).await;
    let ends: Vec<&Value> = seen
        .iter()
        .filter(|f| f["event"]["type"] == "chat.response" && f["event"]["sessionId"] == CHAT)
        .map(|f| &f["event"]["payload"]["oneShot"])
        .collect();
    assert_eq!(ends, [true, true]);

    // The hook's environment lets background work ask: both are asked.
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET context = coalesce(context, '{{}}'::jsonb) || '{{\"executionEnvironmentId\": \"asks\"}}'
               WHERE id = (SELECT session_id FROM hooks WHERE id = '{id}');
             UPDATE hooks SET next_run_at = now() - interval '1 minute',
               action_config = jsonb_set(action_config, '{{agentPrompt}}', '\"ASK-RUN-4\"') WHERE id = '{id}'"
        ),
    )
    .await;
    let runs = fire(&pool).await;
    answer_all(&mut live, &mut seen).await;
    finish(runs).await;
    // So does a program that looks after the questions itself (an eval run):
    // its end is marked as a program's all the same.
    seen.clear();
    let turn = tokio::spawn({
        let app = live.app.clone();
        let body = json!({"message": "ASK-RUN-5", "sessionId": CHAT, "oneShot": true, "waitForApproval": true});
        async move { request(&app, "POST", "/api/chat", body).await }
    });
    answer_all(&mut live, &mut seen).await;
    let (status, body) = turn.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let end = live.event("chat.response", &mut seen).await;
    assert_eq!(end["payload"]["oneShot"], true, "{end}");
    for n in 4..6 {
        let [shell, mcp, question, secret] = told(n);
        assert!(shell.contains(&format!("ran-{}", n + 100)), "{shell}");
        assert!(mcp.contains("mcp-ran"), "{mcp}");
        assert!(question.contains("\"approved\":true"), "{question}");
        assert!(!secret.contains("Nobody can answer"), "{secret}");
    }
    bridge().disconnect("fake").await;
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A vendor CLI in a hook run: its own tool and the Octipus tool it calls are
/// refused, and nobody is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hooks_cli_run_is_refused_at_once() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    ask(&pool, &["shell(*)", "cli-native:Bash(*)"]).await;
    rows_with(&pool, bin.path(), "chat-model", ASKING_CLAUDE).await;
    let state = Live::state(&pool);
    let live = Live::serve(&state).await;
    schedule_actions::bind(&state);
    let id = hook(&pool, "build it").await;
    finish(fire(&pool).await).await;
    let answer = answered(&pool, &id).await;
    assert!(answer.contains("deny "), "{answer}");
    assert!(!answer.contains("ran-42"), "{answer}");
    assert_eq!(questions(&pool).await, 0);
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn companion_owner_followup_can_ask_but_cannot_supply_the_decision() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let fake = Fake::start(["OWNER", "BACKGROUND"].map(|tag| json!({
        "when": format!("WORK-{tag}"), "content": "", "tool_calls": [
            call(tag, "request_user_approval", &json!({"summary":"Project changes","question":"Implement locally?"}))
        ]
    })).to_vec()).await;
    seed(&pool, &fake, root.path()).await;
    setting(&pool, "agent.promptTier", "full", "string").await;
    let state = state(&pool);
    let app = router(state.clone());
    let goal = uuid::Uuid::new_v4();
    exec(&pool, &format!(
        "INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
          acceptance_criteria, state) VALUES ('{goal}', '{ALICE}', '{WS_A}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active');
         INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership)
           VALUES ('{goal}', '{CHAT}', 'work', 'owner');
         INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, basis)
           VALUES ('{goal}', gen_random_uuid(), '{CHAT}', 'steer_session', 'WORK-OWNER approved',
             jsonb_build_object('source','owner_message','messageId',gen_random_uuid(),'quote','approved'));"
    )).await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (_, pending) =
                request(&app, "GET", "/api/chat/approvals/pending", Value::Null).await;
            let prompt = &pending["approvals"][0];
            if let Some(id) = prompt["requestId"].as_str() {
                assert_eq!(prompt["question"], "Implement locally?");
                break id.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the linked session should ask the owner");
    exec(&pool, &format!(
        "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, basis)
           VALUES ('{goal}', gen_random_uuid(), '{CHAT}', 'steer_session', 'WORK-BACKGROUND approved',
             jsonb_build_object('source','goal','messageId',gen_random_uuid(),'quote','approved'));"
    )).await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let wait: String =
        sqlx::query_scalar("SELECT result FROM companion_actions WHERE status='queued' AND session_id = (SELECT session_id FROM agent_approvals WHERE status='pending')")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(wait.contains("approval"), "{wait}");
    let (status, _) = request(
        &app,
        "POST",
        "/api/chat/approve",
        json!({"requestId":id, "approved":false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            octipus_api::companion_dispatch::tick(&state).await.unwrap();
            let done: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM companion_actions WHERE status='completed'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if done == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the background turn must not wait for an approval");
    let results: HashMap<_, _> = fake
        .chats
        .lock()
        .unwrap()
        .iter()
        .flat_map(tool_results)
        .collect();
    assert!(results["OWNER"].contains("false"), "{results:?}");
    assert!(results["BACKGROUND"].contains("unattended"), "{results:?}");
    pool.close().await;
    drop(pg);
}
