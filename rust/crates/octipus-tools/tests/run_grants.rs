//! Pipeline grants in the approval route (baab996b (a)), against
//! src/security/approval-route.ts, approved-calls.ts and
//! pipeline-permissions.ts: a call approved for this stage, the run
//! permission profile, the overnight profile's recorded denials (with
//! Node's `profileRevision`), `rememberRunDecision`'s run-wide grant, and
//! the refusals (root, another user, a finished pipeline).
//!
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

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
        ..ApprovalCall::default()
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
    // A call that a person confirms each time: the profile does not stand in
    // for that, the grant for exactly this call does.
    let each = |command| ApprovalCall {
        each_call: true,
        ..shell(command)
    };
    let (r, _, _) = route(&db, &stage, &each("npm test"), Level::Ask, None).await;
    assert_eq!(r, Route::Deny);
    let (r, s, _) = route(&db, &stage, &each("make lint"), Level::Ask, None).await;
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

#[tokio::test(flavor = "multi_thread")]
async fn run_profiles_recheck_scope_status_and_stored_approval() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let stage = caller(U1, "build");
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_some()
    );

    for (field, value) in [
        ("user", U2),
        ("session", "66666666-6666-4666-8666-666666666666"),
        ("workspace", "88888888-8888-4888-8888-888888888888"),
        ("pipeline", "not-a-uuid"),
        ("pipeline", "88888888-8888-4888-8888-888888888888"),
        ("attempt", ""),
    ] {
        let mut other = stage.clone();
        match field {
            "user" => other.user_id = value.into(),
            "session" => other.session_id = value.into(),
            "workspace" => other.workspace_id = Some(value.into()),
            "pipeline" => {
                other.metadata.insert("pipelineId".into(), json!(value));
            }
            "attempt" => {
                other.metadata.remove("attemptId");
            }
            _ => unreachable!(),
        }
        assert!(
            run_grants::run_permission_profile(&db, &other)
                .await
                .is_none(),
            "{field}: {value}"
        );
    }

    for (status, allowed) in [
        ("awaiting_approval", true),
        ("completed", false),
        ("running", true),
    ] {
        sqlx::query("UPDATE pipelines SET status = $2::pipeline_status WHERE id = $1::uuid")
            .bind(P1)
            .bind(status)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            run_grants::run_permission_profile(&db, &stage)
                .await
                .is_some(),
            allowed
        );
    }
    let original = metadata(&db).await;
    for changed in [
        {
            let mut m = original.clone();
            m["permissionProfile"]["approvedBy"] = json!(U2);
            m
        },
        {
            let mut m = original.clone();
            m["permissionProfile"]["repoPath"] = json!("/other");
            m
        },
        {
            let mut m = original.clone();
            m["permissionProfile"]["profile"]["extra"] = json!(true);
            m
        },
        {
            let mut m = original.clone();
            m["companionGoalId"] = json!("goal");
            m
        },
        json!({}),
        json!([]),
        Value::Null,
    ] {
        sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
            .bind(P1)
            .bind(changed.to_string())
            .execute(&db)
            .await
            .unwrap();
        assert!(
            run_grants::run_permission_profile(&db, &stage)
                .await
                .is_none(),
            "{changed}"
        );
    }
    let mut run = original;
    run["permissionProfile"]["profile"]["executionScope"] = json!("run");
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(run.to_string())
        .execute(&db)
        .await
        .unwrap();
    let mut child = stage;
    child.metadata.remove("attemptId");
    assert!(
        run_grants::run_permission_profile(&db, &child)
            .await
            .is_some()
    );
    child.metadata.remove("nodeKey");
    assert!(
        run_grants::run_permission_profile(&db, &child)
            .await
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_flow_consent_is_live_and_database_failure_is_tainted() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let stage = caller(U1, "build");
    let call = shell("make lint");
    let check = Call {
        tool_id: call.tool_id.clone(),
        tool_name: call.tool_name.clone(),
        action: call.action.clone(),
        args: call.args.clone(),
    };
    let mut m = metadata(&db).await;
    m["approvedCalls"][0]["flowConsent"] =
        json!({"secret": false, "private": false, "suspicious": false});
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(m.to_string())
        .execute(&db)
        .await
        .unwrap();
    assert!(run_grants::is_approved_call(&db, &stage, &check, &call.scoped_args, true).await);
    for label in [
        json!({"private": "document"}),
        json!({"secret": true}),
        json!({"suspicious": "web"}),
    ] {
        sqlx::query("UPDATE sessions SET flow_label = $2::jsonb WHERE id = $1::uuid")
            .bind(S1)
            .bind(label.to_string())
            .execute(&db)
            .await
            .unwrap();
        assert!(
            !run_grants::is_approved_call(&db, &stage, &check, &call.scoped_args, true).await,
            "{label}"
        );
        assert!(run_grants::is_approved_call(&db, &stage, &check, &call.scoped_args, false).await);
    }
    m["approvedCalls"][0]["flowConsent"] =
        json!({"secret": true, "private": true, "suspicious": true});
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(m.to_string())
        .execute(&db)
        .await
        .unwrap();
    assert!(run_grants::is_approved_call(&db, &stage, &check, &call.scoped_args, true).await);
    // Revoking the grant takes effect on the next check, without a cache refresh.
    m["approvedCalls"] = json!([]);
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(m.to_string())
        .execute(&db)
        .await
        .unwrap();
    assert!(!run_grants::is_approved_call(&db, &stage, &check, &call.scoped_args, true).await);
    db.close().await;
    let taint = run_grants::stored_flow_label(&db, S1).await;
    assert!(taint.secret && taint.private && taint.suspicious);
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_none()
    );
    assert!(!run_grants::is_approved_call(&db, &stage, &check, &call.scoped_args, false).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn remembering_decisions_obeys_profile_and_request_scope() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let stage = caller(U1, "build");
    let op = shell("./deploy.sh");
    let call = Call {
        tool_id: op.tool_id.clone(),
        tool_name: op.tool_name.clone(),
        action: op.action.clone(),
        args: op.args.clone(),
    };
    sqlx::query(
        "INSERT INTO permission_requests (id, user_id, agent_id, session_id, skill_id, action, status, context)
         VALUES ($1::uuid, $2::uuid, 'stage-agent', $3::uuid, 'shell', 'execute', 'approved',
                 '{\"flowConsent\":{\"secret\":true,\"private\":true,\"suspicious\":true}}'::jsonb)",
    ).bind(R1).bind(U1).bind(S1).execute(&db).await.unwrap();
    let original = metadata(&db).await;
    let mut disabled = original.clone();
    disabled["permissionProfile"]["profile"]["rememberDecisions"] = json!(false);
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(disabled.to_string())
        .execute(&db)
        .await
        .unwrap();
    run_grants::remember_run_decision(&db, &stage, &call, &op.scoped_args, R1).await;
    assert_eq!(
        metadata(&db).await["approvedCalls"],
        original["approvedCalls"]
    );
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(original.to_string())
        .execute(&db)
        .await
        .unwrap();
    // The internal remember hook may record a grant, but must never copy
    // another request scope's flow consent into it.
    for (column, value) in [
        ("user_id", U2),
        ("session_id", "66666666-6666-4666-8666-666666666666"),
        ("workspace_id", "88888888-8888-4888-8888-888888888888"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE permission_requests SET {column} = $2::uuid WHERE id = $1::uuid"
        )))
        .bind(R1)
        .bind(value)
        .execute(&db)
        .await
        .unwrap();
        run_grants::remember_run_decision(&db, &stage, &call, &op.scoped_args, R1).await;
        let latest = metadata(&db).await;
        assert!(
            latest["approvedCalls"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .get("flowConsent")
                .is_none(),
            "{column}"
        );
        sqlx::query("UPDATE permission_requests SET user_id = $2::uuid, session_id = $3::uuid, workspace_id = NULL WHERE id = $1::uuid")
            .bind(R1).bind(U1).bind(S1).execute(&db).await.unwrap();
    }
    run_grants::remember_run_decision(&db, &stage, &call, &op.scoped_args, R1).await;
    let latest = metadata(&db).await;
    let grant = latest["approvedCalls"].as_array().unwrap().last().unwrap();
    assert_eq!(
        grant["flowConsent"],
        json!({"secret": true, "private": true, "suspicious": true})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_metadata_appends_keep_all_entries_and_profile() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let original = metadata(&db).await;
    let started = std::time::Instant::now();
    let mut joins = tokio::task::JoinSet::new();
    for index in 0..32 {
        let db = db.clone();
        joins.spawn(async move {
            run_grants::append_run_metadata(&db, P1, "deniedRequests", &json!({"index": index}))
                .await
                .unwrap();
        });
    }
    while let Some(join) = joins.join_next().await {
        join.unwrap();
    }
    let stored = metadata(&db).await;
    let indices: std::collections::BTreeSet<_> = stored["deniedRequests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["index"].as_u64().unwrap())
        .collect();
    assert_eq!(stored["deniedRequests"].as_array().unwrap().len(), 32);
    assert_eq!(indices, (0..32).collect());
    assert_eq!(stored["permissionProfile"], original["permissionProfile"]);
    assert_eq!(stored["approvedCalls"], original["approvedCalls"]);
    eprintln!(
        "32 concurrent metadata appends: {:?} (informational, no timing threshold)",
        started.elapsed()
    );

    let stage = caller(U1, "build");
    let started = std::time::Instant::now();
    for _ in 0..32 {
        let (r, source, _) = route(&db, &stage, &shell("npm test"), Level::Ask, None).await;
        assert_eq!(
            (r, source.as_deref()),
            (Route::Execute, Some("pipeline-approval"))
        );
    }
    eprintln!(
        "32 pipeline approval routes: {:?} (informational, no timing threshold)",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pipeline_dispatch_uses_effective_args_and_records_authorization() {
    use octipus_tools::middleware::{DispatchError, dispatch};
    use octipus_tools::permissions::{Permission, Rules};
    use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Harmless handler exercises middleware without starting a shell process.
    struct Probe {
        handlers: Vec<Handler>,
        calls: AtomicUsize,
    }
    impl ToolGroup for Probe {
        fn id(&self) -> &'static str {
            "shell"
        }
        fn handlers(&self) -> &[Handler] {
            &self.handlers
        }
        fn permissions(&self) -> &[Permission] {
            &[Permission {
                action: "execute",
                description: "QA probe",
                default_level: Level::Ask,
                dangerous: true,
            }]
        }
        fn profile_args(
            &self,
            _: &str,
            args: &Map<String, Value>,
            _: &ToolContext,
        ) -> Map<String, Value> {
            let mut effective = args.clone();
            effective.insert("cwd".into(), json!("/repo"));
            effective
        }
        fn run(
            &self,
            _: &str,
            args: &Map<String, Value>,
            ctx: &ToolContext,
        ) -> Result<Value, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                !args.contains_key("cwd"),
                "only the profile sees effective args"
            );
            Ok(json!({"authorizationSource": ctx.authorization_source}))
        }
    }
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let probe = Arc::new(Probe {
        handlers: vec![Handler {
            name: "run",
            description: "QA probe",
            permission_action: "execute",
            parameters: parameter_schema(&[("command", "string", "Command", true, None)]),
        }],
        calls: AtomicUsize::new(0),
    });
    let group: Arc<dyn ToolGroup> = probe.clone();
    let stage = caller(U1, "build");
    let ctx = ToolContext {
        user_id: U1.into(),
        session_id: S1.into(),
        agent_id: stage.agent_id.clone(),
        ..ToolContext::default()
    };
    let args = obj(&json!({"command": "npm test"}));
    assert_eq!(
        dispatch(&db, &Rules::defaults(), &group, "run", &args, &stage, &ctx)
            .await
            .unwrap(),
        json!({"authorizationSource": "pipeline-approval"})
    );
    let deny = Rules::from_setting(Some(&json!({"deny": ["shell(*)"]})));
    assert!(matches!(
        dispatch(&db, &deny, &group, "run", &args, &stage, &ctx).await,
        Err(DispatchError::NotExecuted(_))
    ));
    sqlx::query("UPDATE pipelines SET status = 'completed' WHERE id = $1::uuid")
        .bind(P1)
        .execute(&db)
        .await
        .unwrap();
    assert!(matches!(
        dispatch(&db, &Rules::defaults(), &group, "run", &args, &stage, &ctx).await,
        Err(DispatchError::ApprovalBlocked(_))
    ));
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT details->>'authorizationSource' FROM audit_log WHERE action = 'permission_granted'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(sources, ["pipeline-approval"]);
    let states: Vec<String> = sqlx::query_scalar("SELECT status FROM tool_actions")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(states, ["completed"]);
}

fn tool(tool_id: &str, action: &str, name: &str) -> ApprovalCall {
    ApprovalCall {
        tool_id: tool_id.into(),
        action: action.into(),
        tool_name: Some(name.into()),
        args: Some(Map::new()),
        scoped_args: Map::new(),
        ..ApprovalCall::default()
    }
}

/// Known issue #5: the implementation stage asked whether to open an
/// upstream PR; until the user answers, a later stage of the same item
/// (here Code Review) is refused `gh pr create`, the GitHub write tool, a
/// push and an external message, with the question as the reason. Other
/// items and read-only calls are not held, and the answer lifts the gate.
#[tokio::test(flavor = "multi_thread")]
async fn open_question_refuses_later_outward_actions_for_its_item_issue5() {
    const ITEM: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let question = json!({ "openDecisions": { ITEM: {
        "itemId": ITEM, "blockedItemId": ITEM, "nodeKey": "build", "attemptId": "a1",
        "question": "Does the user submit the patch upstream, or may an agent open the PR?" } } });
    sqlx::query("UPDATE pipelines SET metadata = metadata || $2::jsonb WHERE id = $1::uuid")
        .bind(P1)
        .bind(question.to_string())
        .execute(&db)
        .await
        .unwrap();
    let stage = |item: Option<&str>| {
        let mut c = caller(U1, "review");
        if let Some(i) = item {
            c.metadata.insert("itemId".into(), json!(i));
        }
        c
    };
    let review = stage(Some(ITEM));
    for call in [
        shell("gh pr create --fill --base main"),
        shell("cd repo && git push origin HEAD"),
        tool("github", "write", "create_pull_request"),
        tool("git", "push", "push"),
        tool("messaging", "send", "send_message"),
    ] {
        let (r, s, reason) = route(&db, &review, &call, Level::Ask, None).await;
        assert_eq!(
            (r, s.as_deref()),
            (Route::Deny, Some("open-question")),
            "{}",
            call.tool_id
        );
        assert!(reason.unwrap().contains("may an agent open the PR?"));
    }
    // Not outward: the profile's own command still runs for the item.
    let (r, s, _) = route(&db, &review, &shell("npm test"), Level::Ask, None).await;
    assert_eq!(
        (r, s.as_deref()),
        (Route::Execute, Some("pipeline-approval"))
    );
    let (_, s, _) = route(
        &db,
        &review,
        &tool("github", "read", "list_pulls"),
        Level::Allow,
        None,
    )
    .await;
    assert_ne!(s.as_deref(), Some("open-question"));
    // Another item of the run is not held; a stage naming no item is.
    let (_, s, _) = route(
        &db,
        &stage(Some(OTHER)),
        &shell("gh pr create"),
        Level::Ask,
        None,
    )
    .await;
    assert_ne!(s.as_deref(), Some("open-question"));
    let (_, s, _) = route(&db, &stage(None), &shell("gh pr create"), Level::Ask, None).await;
    assert_eq!(s.as_deref(), Some("open-question"));
    // The root agent acts for the user.
    let root = Caller {
        root: true,
        ..review.clone()
    };
    let (_, s, _) = route(&db, &root, &shell("gh pr create"), Level::Ask, None).await;
    assert_ne!(s.as_deref(), Some("open-question"));
    // Answered: the gate lifts.
    sqlx::query("UPDATE pipelines SET metadata = metadata - 'openDecisions' WHERE id = $1::uuid")
        .bind(P1)
        .execute(&db)
        .await
        .unwrap();
    let (_, s, _) = route(&db, &review, &shell("gh pr create"), Level::Ask, None).await;
    assert_ne!(s.as_deref(), Some("open-question"));
}

#[test]
fn outward_actions_are_classified_issue5() {
    let cmd = |c: &str| obj(&json!({ "command": c }));
    for c in [
        "git push",
        "git -C repo push origin main",
        "gh pr create --fill",
        "gh issue comment 5 --body x",
        "gh api repos/o/r/pulls -X POST -f title=x",
        "glab mr create",
        "curl -X POST https://hooks.example/x",
    ] {
        assert!(
            run_grants::outward_action("shell", "execute", Some(&cmd(c))),
            "{c}"
        );
    }
    for c in [
        "git status",
        "gh pr list",
        "gh api repos/o/r/pulls",
        "curl https://x",
        "cargo test",
    ] {
        assert!(
            !run_grants::outward_action("shell", "execute", Some(&cmd(c))),
            "{c}"
        );
    }
    assert!(run_grants::outward_action("github", "manage", None));
    assert!(!run_grants::outward_action("github", "read", None));
    assert!(run_grants::outward_action("mail", "send", None));
    assert!(!run_grants::outward_action("mail", "draft", None));
    assert!(!run_grants::outward_action("git", "write", None));
}
