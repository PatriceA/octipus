//! A tool that asks, over the real path (model, turn, middleware) and with an
//! open socket: the question and its end reach the client once each, however
//! it is answered, and the call goes on with the answer.
use super::steering::{Live, rows_with};
use super::*;

const ASKED: &str = "permission.request";
const RESOLVED: &str = "permission.resolved";

async fn status(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM permission_requests WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// How a question ends.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Approved,
    Denied,
    /// Another process answers: it only writes the row.
    Elsewhere,
    Stopped,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // one server, four ways a question ends
async fn a_tools_question_reaches_open_clients_once() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ends = [End::Approved, End::Denied, End::Elsewhere, End::Stopped];
    let fake = Fake::start(
        (0..ends.len())
            .map(|n| {
                let args = json!({"command": format!("printf ran-%d {}", n + 100)});
                json!({"when": format!("ASK-RUN-{n}"), "content": "",
                       "tool_calls": [call(&format!("c{n}"), "shell__run", &args)]})
            })
            .collect(),
    )
    .await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "permissions.rules",
        &json!({"ask": ["shell(*)"]}).to_string(),
        "json",
    )
    .await;
    rows_with(&pool, bin.path(), "none", "").await;
    let mut live = Live::start(&pool).await;
    live.subscribe().await;

    for (n, end) in ends.into_iter().enumerate() {
        let turn = live.turn(&format!("ASK-RUN-{n} please"));
        let mut seen = Vec::new();
        let asked = live.event(ASKED, &mut seen).await;
        let payload = &asked["payload"];
        let id = payload["requestId"].as_str().unwrap().to_owned();
        assert_eq!(status(&pool, &id).await, "pending", "{end:?}");
        assert_eq!(asked["sessionId"], CHAT);
        assert_eq!(
            (&payload["toolId"], &payload["action"], &payload["toolName"]),
            (&json!("shell"), &json!("execute"), &json!("run")),
            "{payload}"
        );
        assert_eq!(
            payload["args"]["command"],
            format!("printf ran-%d {}", n + 100),
            "{payload}"
        );
        assert_eq!(
            (&payload["workspaceId"], &payload["workspaceName"]),
            (&json!(WS_A), &json!("Default")),
            "{payload}"
        );
        // A client that connects now reads the question once, in the snapshot.
        let mut late = live.again().await;
        let snapshot = late.subscribe().await;
        assert_eq!(snapshot["requests"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["requests"][0]["requestId"], id);

        let respond = |approved: bool| json!({"type": "permission.respond", "requestId": id, "approved": approved});
        match end {
            End::Approved => live.send(respond(true)).await,
            End::Denied => live.send(respond(false)).await,
            End::Elsewhere => {
                exec(
                    &pool,
                    &format!(
                        "UPDATE permission_requests SET status = 'approved' WHERE id = '{id}'"
                    ),
                )
                .await;
            }
            End::Stopped => {
                live.send(json!({"type": "session.stop", "sessionId": CHAT}))
                    .await;
            }
        }
        let resolved = live.event(RESOLVED, &mut seen).await;
        let (told, runs) = match end {
            End::Approved | End::Elsewhere => ("approved", true),
            End::Denied => ("denied", false),
            End::Stopped => ("expired", false),
        };
        assert_eq!(
            resolved["payload"],
            json!({"requestId": id, "status": told}),
            "{end:?}"
        );
        assert_eq!(status(&pool, &id).await, told, "{end:?}");
        let (http, body) = tokio::time::timeout(Duration::from_mins(1), turn)
            .await
            .unwrap_or_else(|_| panic!("{end:?}: the turn did not go on"))
            .unwrap();
        assert_eq!(http, StatusCode::OK, "{end:?} {body}");
        // The call's own output: the model's words never hold the sum.
        let ran = fake
            .chats
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.to_string().contains(&format!("ran-{}", n + 100)));
        assert_eq!(ran, runs, "{end:?} {}", {
            let chats = fake.chats.lock().unwrap();
            json!(chats.iter().map(tool_results).collect::<Vec<_>>())
        });

        live.drain(&mut seen).await;
        let mut also = Vec::new();
        late.drain(&mut also).await;
        let count = |frames: &[Value], kind: &str| {
            frames
                .iter()
                .filter(|f| {
                    f["event"]["type"] == kind && f["event"]["payload"]["requestId"] == id.as_str()
                })
                .count()
        };
        assert_eq!(
            (count(&seen, ASKED), count(&seen, RESOLVED)),
            (1, 1),
            "{end:?}"
        );
        assert_eq!(
            (count(&also, ASKED), count(&also, RESOLVED)),
            (0, 1),
            "{end:?}"
        );
    }
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}

/// A `claude` that asks for its own Bash, then runs an Octipus tool.
pub(super) const ASKING_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request
def out(**e): print(json.dumps(e), flush=True)
sys.stdin.readline()
out(type="system", subtype="init", session_id="v", model="claude-x", claude_code_version="2.1.358")
out(type="control_request", request_id="r1", request={"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "make"}, "tool_use_id": "t1"})
answer = json.loads(sys.stdin.readline())["response"]["response"]["behavior"]
r = urllib.request.Request(os.environ["OCTIPUS_AGENT_URL"].rstrip("/") + "/call",
    json.dumps({"name": "codemode", "arguments": {"code": "return await tools.shell__run({command: 'printf ran-%d 42'})"}}).encode(),
    {"Authorization": "Bearer " + os.environ["OCTIPUS_AGENT_KEY"], "Content-Type": "application/json"})
with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r) as a:
    text = answer + " " + json.dumps(json.load(a))
out(type="result", subtype="success", result=text, session_id="v", num_turns=1, usage={"input_tokens": 1, "output_tokens": 1})
"#;

/// A vendor CLI's own tool and an Octipus tool it calls ask the same way, as
/// one question each, and the run's clock waits with both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cli_runs_questions_reach_open_clients_once() {
    let (pg, _url, pool) = common::start_pg().await;
    let (root, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fake = Fake::start(Vec::new()).await;
    seed(&pool, &fake, root.path()).await;
    setting(
        &pool,
        "permissions.rules",
        &json!({"ask": ["shell(*)", "cli-native:Bash(*)"]}).to_string(),
        "json",
    )
    .await;
    rows_with(&pool, bin.path(), "root-model", ASKING_CLAUDE).await;
    let mut live = Live::start(&pool).await;
    live.subscribe().await;
    let turn = live.turn("build it");
    let mut seen = Vec::new();
    let mut ids = Vec::new();
    for tool in ["cli-native:Bash", "shell"] {
        let asked = live.event(ASKED, &mut seen).await;
        assert_eq!(asked["payload"]["toolId"], tool, "{asked}");
        let id = asked["payload"]["requestId"].clone();
        live.send(json!({"type": "permission.respond", "requestId": id, "approved": true}))
            .await;
        let resolved = live.event(RESOLVED, &mut seen).await;
        assert_eq!(
            resolved["payload"],
            json!({"requestId": id, "status": "approved"})
        );
        ids.push(id);
    }
    let (http, body) = turn.await.unwrap();
    assert_eq!(http, StatusCode::OK, "{body}");
    let answer = body["response"].as_str().unwrap();
    assert!(
        answer.starts_with("allow ") && answer.contains("ran-42"),
        "{answer}"
    );
    live.drain(&mut seen).await;
    let named: Vec<_> = seen
        .iter()
        .filter(|f| ids.contains(&f["event"]["payload"]["requestId"]))
        .map(|f| f["event"]["type"].as_str().unwrap())
        .collect();
    assert_eq!(named, [ASKED, RESOLVED, ASKED, RESOLVED]);
    let waits = seen
        .iter()
        .filter(|f| f["event"]["payload"]["reason"] == "waiting for approval")
        .count();
    assert_eq!(waits, 2);
    drop(live);
    drop(fake);
    pool.close().await;
    drop(pg);
}
