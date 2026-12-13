//! Pipeline grants in the approval route (baab996b (a)), against
//! src/security/approval-route.ts, approved-calls.ts and
//! pipeline-permissions.ts: a call approved for this stage, the run
//! permission profile, the overnight profile's recorded denials (with
//! Node's `profileRevision`), `rememberRunDecision`'s run-wide grant, and
//! the refusals (root, another user, a finished pipeline).
//!
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use octipus_tools::middleware::{ApprovalCall, Caller, Route, route_approval};
use octipus_tools::permissions::Level;
use octipus_tools::run_grants;
use octipus_tools::run_profile::Call;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const S1: &str = "55555555-5555-4555-8555-555555555555";
const P1: &str = "77777777-7777-4777-8777-777777777777";
const R1: &str = "99999999-9999-4999-8999-999999999999";

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

fn shell(command: &str) -> ApprovalCall {
    let args = obj(&json!({ "command": command }));
    let mut scoped = args.clone();
    scoped.insert("cwd".into(), json!("/repo"));
    ApprovalCall {
        tool_id: "shell".into(),
        action: "execute".into(),
        tool_name: Some("run".into()),
        args: Some(args),
        scoped_args: scoped,
    }
}

fn caller(user: &str, node_key: &str) -> Caller {
    Caller {
        agent_id: "stage-agent".into(),
        user_id: user.into(),
        session_id: S1.into(),
        attended: Some(false),
        trigger: "user".into(),
        metadata: obj(&json!({ "pipelineId": P1, "nodeKey": node_key, "attemptId": "a1" })),
        ..Caller::default()
    }
}

async fn seed(db: &PgPool) {
    let fingerprint = octipus_tools::run_profile::call_fingerprint(
        "shell",
        "execute",
        "run",
        &obj(&json!({ "command": "make lint" })),
    );
    let metadata = json!({
        "permissionProfile": {
            "approvedBy": U1, "repoPath": "/repo", "approvedAt": "2026-12-13T00:00:00.000Z",
            "profile": { "repoPath": "/repo", "commands": ["npm test"], "overnight": true },
        },
        "approvedCalls": [{
            "toolId": "shell", "toolName": "run", "action": "execute", "fingerprint": fingerprint,
            "nodeKey": "build", "attemptId": "a1", "hostServices": false,
        }],
    });
    sqlx::query("INSERT INTO users (id, username, preferences) VALUES ($1::uuid, 'u1', '{}'), ($2::uuid, 'u2', '{}')")
        .bind(U1)
        .bind(U2)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ($1::uuid, $2::uuid, 'api', 'x')")
        .bind(S1)
        .bind(U1)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO pipelines (id, root_agent_id, session_id, user_id, title, type, status, metadata)
         VALUES ($1::uuid, 'root', $2::uuid, $3::uuid, 't', 'development', 'running', $4::jsonb)",
    )
    .bind(P1)
    .bind(S1)
    .bind(U1)
    .bind(metadata.to_string())
    .execute(db)
    .await
    .unwrap();
}

async fn metadata(db: &PgPool) -> Value {
    let text: String =
        sqlx::query_scalar("SELECT metadata::text FROM pipelines WHERE id = $1::uuid")
            .bind(P1)
            .fetch_one(db)
            .await
            .unwrap();
    serde_json::from_str(&text).unwrap()
}

async fn route(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
    level: Level,
    source: Option<&str>,
) -> (Route, Option<String>, Option<String>) {
    let r = route_approval(db, caller, call, level, None, source.map(str::to_owned))
        .await
        .unwrap();
    (r.route, r.source, r.reason)
}

#[tokio::test(flavor = "multi_thread")]
async fn pipeline_grants_follow_nodes_approval_route() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let stage = caller(U1, "build");
    let pipeline = Some("pipeline-approval".to_owned());

    // The profile's exact command, and a call approved for this stage.
    let (r, s, _) = route(&db, &stage, &shell("npm test"), Level::Ask, None).await;
    assert_eq!((r, s.clone()), (Route::Execute, pipeline.clone()));
    let (r, s, _) = route(&db, &stage, &shell("make lint"), Level::Ask, None).await;
    assert_eq!((r, s), (Route::Execute, pipeline.clone()));
    // A stage grant is not another stage's.
    let (r, _, _) = route(
        &db,
        &caller(U1, "test"),
        &shell("make lint"),
        Level::Ask,
        None,
    )
    .await;
    assert_eq!(
        r,
        Route::Deny,
        "the overnight profile refuses what it does not cover"
    );
    // Under the flow guard only explicit consent counts: the profile's
    // exact command is explicit, a stage grant without flowConsent is not.
    let (r, s, _) = route(
        &db,
        &stage,
        &shell("npm test"),
        Level::Ask,
        Some("flow-guard"),
    )
    .await;
    assert_eq!((r, s), (Route::Execute, pipeline.clone()));
    let (r, s, reason) = route(
        &db,
        &stage,
        &shell("make lint"),
        Level::Ask,
        Some("flow-guard"),
    )
    .await;
    assert_eq!((r, s.as_deref()), (Route::Deny, Some("pipeline-profile")));
    assert!(
        reason
            .unwrap()
            .contains("flow guard requires consent for this command")
    );

    // Overnight: an uncovered ASK is denied and recorded for the morning.
    let before = metadata(&db).await["deniedRequests"]
        .as_array()
        .map_or(0, Vec::len);
    let (r, s, reason) = route(&db, &stage, &shell("rm -rf build"), Level::Ask, None).await;
    assert_eq!((r, s.as_deref()), (Route::Deny, Some("pipeline-profile")));
    assert_eq!(
        reason.unwrap(),
        format!(
            "Outside the approved overnight profile: command or permission action does not match an approved command or command family. Approval: 2026-12-13T00:00:00.000Z; pipeline {P1}, profile revision 0be7e6cfc58a. Not executed. This denial was recorded for the morning summary; do not bypass it."
        )
    );
    let denied = metadata(&db).await["deniedRequests"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(denied.len(), before + 1);
    let last = denied.last().unwrap();
    assert_eq!(last["command"], "rm -rf build");
    assert_eq!(last["cwd"], "/repo");
    assert_eq!(last["profileRevision"], "0be7e6cfc58a");
    assert!(last.get("decisionSource").is_none());
    // A DENY is recorded too, with its own reason; the route stays deny.
    let (r, _, _) = route(&db, &stage, &shell("shutdown"), Level::Deny, None).await;
    assert_eq!(r, Route::Deny);
    let denied = metadata(&db).await["deniedRequests"]
        .as_array()
        .cloned()
        .unwrap();
    assert_eq!(
        denied.last().unwrap()["reason"],
        "Denied by existing policy"
    );
    assert_eq!(denied.last().unwrap()["command"], "shutdown");

    // Neither the root agent nor another user gets the pipeline's grants.
    let root = Caller {
        root: true,
        ..stage.clone()
    };
    let (r, _, _) = route(&db, &root, &shell("make lint"), Level::Ask, None).await;
    assert_eq!(r, Route::Execute, "a stage grant does not look at root");
    let (r, _, _) = route(&db, &root, &shell("npm test"), Level::Ask, None).await;
    assert_eq!(r, Route::Blocked, "no run profile for the root agent");
    let root_other = Caller {
        root: true,
        ..caller(U1, "test")
    };
    let (r, _, _) = route(&db, &root_other, &shell("npm test"), Level::Ask, None).await;
    assert_eq!(r, Route::Blocked, "no run profile for the root agent");
    let (r, _, _) = route(
        &db,
        &caller(U2, "build"),
        &shell("npm test"),
        Level::Ask,
        None,
    )
    .await;
    assert_eq!(r, Route::Blocked);

    // rememberRunDecision: a person's approval becomes a run-wide grant of
    // the effective arguments, with the consent recorded on the request.
    sqlx::query(
        "INSERT INTO permission_requests (id, user_id, agent_id, session_id, skill_id, action, status, context)
         VALUES ($1::uuid, $2::uuid, 'stage-agent', $3::uuid, 'shell', 'execute', 'approved',
                 '{\"flowConsent\":{\"secret\":false,\"private\":true,\"suspicious\":false}}'::jsonb)",
    )
    .bind(R1)
    .bind(U1)
    .bind(S1)
    .execute(&db)
    .await
    .unwrap();
    let deploy = shell("./deploy.sh");
    let call = Call {
        tool_id: "shell".into(),
        tool_name: Some("run".into()),
        action: "execute".into(),
        args: deploy.args.clone(),
    };
    run_grants::remember_run_decision(&db, &stage, &call, &deploy.scoped_args, R1).await;
    let grant = metadata(&db).await["approvedCalls"]
        .as_array()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert_eq!(grant["nodeKey"], "*");
    assert_eq!(
        grant["flowConsent"],
        json!({ "secret": false, "private": true, "suspicious": false })
    );
    assert_eq!(
        grant["fingerprint"],
        octipus_tools::run_profile::call_fingerprint(
            "shell",
            "execute",
            "run",
            &deploy.scoped_args
        )
    );
    // It holds for every stage of the run the profile's approver runs.
    let (r, s, _) = route(&db, &caller(U1, "test"), &deploy, Level::Ask, None).await;
    assert_eq!((r, s), (Route::Execute, pipeline.clone()));
    // A different cwd is a different call.
    let mut elsewhere = deploy.clone();
    elsewhere.scoped_args.insert("cwd".into(), json!("/other"));
    let (r, _, _) = route(&db, &caller(U1, "test"), &elsewhere, Level::Ask, None).await;
    assert_eq!(r, Route::Deny);

    // A finished pipeline grants nothing.
    sqlx::query("UPDATE pipelines SET status = 'completed' WHERE id = $1::uuid")
        .bind(P1)
        .execute(&db)
        .await
        .unwrap();
    let (r, _, _) = route(&db, &stage, &shell("npm test"), Level::Ask, None).await;
    assert_eq!(r, Route::Blocked);
}
