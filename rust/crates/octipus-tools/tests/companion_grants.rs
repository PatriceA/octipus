//! The companion's grants in the approval route (baab996b remainder),
//! against src/security/approval-route.ts and
//! src/core/companion/permissions.ts: owner-enabled coordination, a
//! maintenance session's activation and delegated profile, a companion
//! goal's approved run profile, and a companion-goal pipeline's run
//! profile. Every refusal re-reads its row at decision time.
//!
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use octipus_tools::companion::maintenance_runtime;
use octipus_tools::middleware::{ApprovalCall, Caller, Route, route_approval};
use octipus_tools::permissions::Level;
use octipus_tools::run_grants;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "33333333-3333-4333-8333-333333333333";
const S1: &str = "55555555-5555-4555-8555-555555555555";
const S2: &str = "66666666-6666-4666-8666-666666666666";
const G1: &str = "77777777-7777-4777-8777-777777777777";
const P1: &str = "88888888-8888-4888-8888-888888888888";
const I1: &str = "99999999-9999-4999-8999-999999999999";

fn obj(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap()
}

fn shell(command: &str, cwd: &str) -> ApprovalCall {
    let args = obj(&json!({ "command": command, "cwd": cwd }));
    ApprovalCall {
        tool_id: "shell".into(),
        action: "execute".into(),
        tool_name: Some("run".into()),
        args: Some(args.clone()),
        scoped_args: args,
        ..ApprovalCall::default()
    }
}

fn companion(name: &str) -> ApprovalCall {
    ApprovalCall {
        tool_id: "companion".into(),
        action: name.into(),
        tool_name: Some(name.into()),
        args: Some(Map::new()),
        scoped_args: Map::new(),
        ..ApprovalCall::default()
    }
}

fn caller(session: &str) -> Caller {
    Caller {
        agent_id: "agent".into(),
        user_id: U1.into(),
        session_id: session.into(),
        workspace_id: Some(W1.into()),
        attended: Some(false),
        trigger: "user".into(),
        ..Caller::default()
    }
}

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap();
}

async fn seed(db: &PgPool) {
    exec(
        db,
        &format!(
            "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}'), ('{U2}', 'u2', '{{}}');
             INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{W1}', '{U1}', 'personal', 'A', 'a', '/w/a');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{S1}', '{U1}', '{W1}', 'api', 'x'), ('{S2}', '{U1}', '{W1}', 'api', 'y');
             INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, execution_policy)
             VALUES ('{G1}', '{U1}', '{W1}', gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active',
               '{{\"approvedBy\": \"{U1}\", \"approvedAt\": \"2026-12-14T00:00:00.000Z\",
                 \"profile\": {{\"executionScope\": \"run\", \"repoPath\": \"/repo\"}}}}');
             INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) VALUES ('{G1}', '{S1}', 'work', 'owner');"
        ),
    )
    .await;
}

async fn route(
    db: &PgPool,
    caller: &Caller,
    call: &ApprovalCall,
    source: Option<&str>,
) -> (Route, Option<String>) {
    let r = route_approval(
        db,
        caller,
        call,
        Level::Ask,
        None,
        source.map(str::to_owned),
    )
    .await
    .unwrap();
    (r.route, r.source)
}

fn granted(source: &str) -> (Route, Option<String>) {
    (Route::Execute, Some(source.into()))
}

fn asks() -> (Route, Option<String>) {
    (Route::Blocked, None)
}

#[test]
fn maintenance_runtime_rejects_invalid_config_and_accepts_schema_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let valid = json!({ "enabled": true, "userId": U1, "roots": [root] });
    assert!(maintenance_runtime(Some(&valid), U1).is_ok());
    assert!(maintenance_runtime(Some(&valid), U2).is_err());
    for (key, value) in [
        ("enabled", json!("true")),
        ("userId", json!("invalid")),
        ("roots", json!([])),
        ("roots", json!(["relative"])),
        ("roots", json!([null])),
        ("roots", json!(vec![root.clone(); 31])),
        ("hostServices", json!(1)),
        ("sshAgent", Value::Null),
        ("allowActivation", json!("yes")),
        ("interruptionPolicy", json!("unknown")),
        ("unexpected", json!(true)),
    ] {
        let mut config = valid.clone();
        config[key] = value;
        assert!(maintenance_runtime(Some(&config), U1).is_err(), "{config}");
    }
    let mut at_limit = valid.clone();
    at_limit["roots"] = json!(vec![root; 30]);
    assert_eq!(
        maintenance_runtime(Some(&at_limit), U1)
            .unwrap()
            .roots
            .len(),
        30
    );
    for config in [Value::Null, json!(false), json!([]), json!({})] {
        assert!(maintenance_runtime(Some(&config), U1).is_err());
    }
    assert!(maintenance_runtime(None, U1).is_err());
    for (path, expected) in [
        (
            format!("/{}", "a".repeat(1_999)),
            "A maintenance directory is unavailable",
        ),
        (format!("/{}", "a".repeat(2_000)), "roots are invalid"),
        (
            format!("/{}a", "😀".repeat(999)),
            "A maintenance directory is unavailable",
        ),
        (format!("/{}", "😀".repeat(1_000)), "roots are invalid"),
    ] {
        let config = json!({ "enabled": true, "userId": U1, "roots": [path] });
        assert_eq!(
            maintenance_runtime(Some(&config), U1).unwrap_err(),
            expected
        );
    }
}

#[cfg(unix)]
#[test]
fn maintenance_runtime_rejects_files_and_symlink_targets() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("file"), "fixture").unwrap();
    std::os::unix::fs::symlink(&root, root.join("alias")).unwrap();
    for path in [root.join("file"), root.join("alias"), root.join("missing")] {
        let config = json!({ "enabled": true, "userId": U1, "roots": [path] });
        assert!(maintenance_runtime(Some(&config), U1).is_err());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn coordination_rechecks_supervisor_ownership_and_scope_on_each_call() {
    let (pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    exec(&db, &format!(
        "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, supervisor_session_id)
         VALUES ('{U1}', '{W1}', true, 'repair', '{S2}')"
    )).await;
    let c = caller(S2);
    let call = companion("start_maintenance");
    assert_eq!(
        route(&db, &c, &call, None).await,
        granted("companion-coordination")
    );
    for (break_it, mend) in [
        (
            "UPDATE sessions SET status = 'paused'",
            "UPDATE sessions SET status = 'active'",
        ),
        (
            "UPDATE sessions SET user_id = '22222222-2222-4222-8222-222222222222'",
            "UPDATE sessions SET user_id = '11111111-1111-4111-8111-111111111111'",
        ),
        (
            "UPDATE companion_settings SET supervisor_session_id = '55555555-5555-4555-8555-555555555555'",
            "UPDATE companion_settings SET supervisor_session_id = '66666666-6666-4666-8666-666666666666'",
        ),
        (
            "UPDATE workspaces SET archived_at = now()",
            "UPDATE workspaces SET archived_at = NULL",
        ),
        (
            "UPDATE users SET is_active = false",
            "UPDATE users SET is_active = true",
        ),
    ] {
        exec(&db, break_it).await;
        assert_eq!(route(&db, &c, &call, None).await, asks(), "{break_it}");
        exec(&db, mend).await;
        assert_eq!(
            route(&db, &c, &call, None).await,
            granted("companion-coordination"),
            "{mend}"
        );
    }
    let start = std::time::Instant::now();
    for _ in 0..64 {
        assert_eq!(
            route(&db, &c, &call, None).await,
            granted("companion-coordination")
        );
    }
    eprintln!(
        "64 fresh Postgres coordination decisions: {:?}",
        start.elapsed()
    );
    // Measure grant latency without a flaky wall-clock pass threshold.
    db.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread")]
async fn activation_requires_live_binding_even_without_an_incident() {
    let (pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let config = json!({ "enabled": true, "userId": U1, "roots": [root], "allowActivation": true });
    let runtime = maintenance_runtime(Some(&config), U1).unwrap();
    exec(
        &db,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision)
           VALUES ('{U1}', '{W1}', true, 'repair', 4);
         UPDATE companion_goals SET execution_policy = NULL;
         UPDATE sessions SET context = jsonb_build_object('companionMaintenance',
           jsonb_build_object('binding', '{}', 'authorityRevision', 4)) WHERE id = '{S1}';",
            runtime.binding
        ),
    )
    .await;
    let c = Caller {
        companion_maintenance: Some(config),
        ..caller(S1)
    };
    for name in ["activate", "maintenance_review", "reconcile_activation"] {
        let call = companion(name);
        assert_eq!(
            route(&db, &c, &call, None).await,
            granted("companion-activation")
        );
        assert_eq!(
            route_approval(&db, &c, &call, Level::Deny, None, None)
                .await
                .unwrap()
                .route,
            Route::Deny
        );
        assert_eq!(
            route(&db, &c, &call, Some("flow-guard")).await,
            // Node approval-route.ts grants activation even for a flow-guard ASK.
            granted("companion-activation")
        );
        let remote = Caller {
            trigger: "remote".into(),
            ..c.clone()
        };
        assert_ne!(
            route(&db, &remote, &call, None).await,
            granted("companion-activation")
        );
        exec(&db, "UPDATE companion_settings SET revision = 5").await;
        assert_eq!(route(&db, &c, &call, None).await, asks());
        exec(&db, "UPDATE companion_settings SET revision = 4").await;
    }
    // Pausing the goal revokes activation immediately, without a new caller.
    exec(&db, "UPDATE companion_goals SET state = 'paused'").await;
    assert_eq!(route(&db, &c, &companion("activate"), None).await, asks());
    db.close().await;
    drop(pg);
}

#[tokio::test(flavor = "multi_thread")]
async fn companion_goal_profile_grants_only_while_every_row_holds() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let c = caller(S1);
    let inside = shell("anything --at-all", "/repo/sub");

    assert_eq!(
        route(&db, &c, &inside, None).await,
        granted("companion-goal")
    );
    // A call that is confirmed by itself is not covered.
    let each = ApprovalCall {
        each_call: true,
        ..shell("anything --at-all", "/repo/sub")
    };
    assert_eq!(route(&db, &c, &each, None).await, asks());
    // A run profile carries data-flow consent: a flow-guard ask is covered too.
    assert_eq!(
        route(&db, &c, &inside, Some("flow-guard")).await,
        granted("companion-goal")
    );
    assert_eq!(
        route(&db, &c, &shell("ls", "/elsewhere"), None).await,
        asks()
    );
    // Not the goal's session, a remote turn, a DENY.
    assert_eq!(route(&db, &caller(S2), &inside, None).await, asks());
    let remote = Caller {
        trigger: "remote".into(),
        ..c.clone()
    };
    assert_ne!(
        route(&db, &remote, &inside, None).await,
        granted("companion-goal")
    );
    let r = route_approval(&db, &c, &inside, Level::Deny, None, None)
        .await
        .unwrap();
    assert_eq!(r.route, Route::Deny);

    // Each row is re-read: goal state, approver, scope, link, workspace, account.
    for (break_it, mend) in [
        (
            "UPDATE companion_goals SET state = 'paused'",
            "UPDATE companion_goals SET state = 'active'",
        ),
        (
            "UPDATE companion_goals SET execution_policy = jsonb_set(execution_policy, '{approvedBy}', '\"22222222-2222-4222-8222-222222222222\"')",
            "UPDATE companion_goals SET execution_policy = jsonb_set(execution_policy, '{approvedBy}', '\"11111111-1111-4111-8111-111111111111\"')",
        ),
        (
            "UPDATE companion_goals SET execution_policy = jsonb_set(execution_policy, '{profile,executionScope}', '\"commands\"')",
            "UPDATE companion_goals SET execution_policy = jsonb_set(execution_policy, '{profile,executionScope}', '\"run\"')",
        ),
        (
            "UPDATE companion_session_links SET active = false",
            "UPDATE companion_session_links SET active = true",
        ),
        (
            "UPDATE companion_session_links SET ownership = 'observer'",
            "UPDATE companion_session_links SET ownership = 'owner'",
        ),
        (
            "UPDATE sessions SET status = 'completed'",
            "UPDATE sessions SET status = 'active'",
        ),
        (
            "UPDATE workspaces SET archived_at = now()",
            "UPDATE workspaces SET archived_at = NULL",
        ),
        (
            "UPDATE users SET is_active = false",
            "UPDATE users SET is_active = true",
        ),
    ] {
        exec(&db, break_it).await;
        assert_eq!(route(&db, &c, &inside, None).await, asks(), "{break_it}");
        exec(&db, mend).await;
        assert_eq!(
            route(&db, &c, &inside, None).await,
            granted("companion-goal"),
            "{mend}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn coordination_covers_only_the_supervisors_controller_tools() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    exec(
        &db,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, supervisor_session_id)
             VALUES ('{U1}', '{W1}', true, 'coordinate', '{S2}')"
        ),
    )
    .await;
    let sup = caller(S2);
    assert_eq!(
        route(&db, &sup, &companion("update"), None).await,
        granted("companion-coordination")
    );
    // Not for a flow-guard ask, another session, a repair-only tool, a background turn's user-only tool.
    assert_eq!(
        route(&db, &sup, &companion("update"), Some("flow-guard")).await,
        (Route::Blocked, Some("flow-guard".into()))
    );
    assert_eq!(
        route(&db, &caller(S1), &companion("update"), None).await,
        asks()
    );
    assert_eq!(
        route(&db, &sup, &companion("start_maintenance"), None).await,
        asks()
    );
    let background = Caller {
        trigger: "schedule".into(),
        ..sup.clone()
    };
    assert_eq!(
        route(&db, &background, &companion("create"), None).await,
        asks()
    );
    assert_eq!(
        route(&db, &sup, &companion("create"), None).await,
        granted("companion-coordination")
    );
    exec(&db, "UPDATE companion_settings SET autonomy = 'observe'").await;
    assert_eq!(route(&db, &sup, &companion("read"), None).await, asks());
    exec(
        &db,
        "UPDATE companion_settings SET autonomy = 'repair', enabled = false",
    )
    .await;
    assert_eq!(route(&db, &sup, &companion("update"), None).await, asks());
}

#[tokio::test(flavor = "multi_thread")]
async fn maintenance_session_grants_under_its_binding_revision_and_incident() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    std::fs::create_dir(format!("{root}/sub")).unwrap();
    let config = json!({ "enabled": true, "userId": U1, "roots": [root] });
    let runtime = maintenance_runtime(Some(&config), U1).unwrap();
    exec(
        &db,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision)
               VALUES ('{U1}', '{W1}', true, 'repair', 4);
             INSERT INTO companion_incidents (id, goal_id, session_id, fingerprint, category, summary, state, strategies)
               VALUES ('{I1}', '{G1}', '{S1}', 'f', 'c', 's', 'repairing', '[\"a\"]');
             UPDATE companion_goals SET execution_policy = NULL;
             UPDATE sessions SET context = jsonb_build_object('companionMaintenance',
               jsonb_build_object('binding', '{}', 'authorityRevision', 4, 'incidentId', '{I1}', 'strategyIndex', 1))
             WHERE id = '{S1}';",
            runtime.binding
        ),
    )
    .await;
    let c = Caller {
        companion_maintenance: Some(config.clone()),
        ..caller(S1)
    };
    let inside = shell("systemctl --user restart x", &format!("{root}/sub"));
    assert_eq!(
        route(&db, &c, &inside, None).await,
        granted("companion-goal")
    );
    assert_eq!(
        route(&db, &c, &companion("maintenance_review"), None).await,
        granted("companion-activation")
    );
    // `activate` needs `allowActivation`.
    assert_eq!(route(&db, &c, &companion("activate"), None).await, asks());
    let allow = json!({ "enabled": true, "userId": U1, "roots": [root], "allowActivation": true });
    let changed = Caller {
        companion_maintenance: Some(allow),
        ..c.clone()
    };
    // A changed configuration is a changed binding: nothing is granted.
    assert_eq!(
        route(&db, &changed, &companion("activate"), None).await,
        asks()
    );
    assert_eq!(route(&db, &changed, &inside, None).await, asks());
    // Outside the roots, Node's resolve throws: the call fails.
    let outside = shell("ls", "/etc");
    assert!(
        route_approval(&db, &c, &outside, Level::Ask, None, None)
            .await
            .is_err()
    );
    // No configuration, a moved revision, an incident no longer repairing.
    let unset = Caller {
        companion_maintenance: None,
        ..c.clone()
    };
    assert_eq!(route(&db, &unset, &inside, None).await, asks());
    exec(&db, "UPDATE companion_settings SET revision = 5").await;
    assert_eq!(route(&db, &c, &inside, None).await, asks());
    exec(&db, "UPDATE companion_settings SET revision = 4").await;
    assert_eq!(
        route(&db, &c, &inside, None).await,
        granted("companion-goal")
    );
    exec(
        &db,
        "UPDATE companion_incidents SET strategies = '[\"a\", \"b\"]'",
    )
    .await;
    assert_eq!(route(&db, &c, &inside, None).await, asks());
    exec(
        &db,
        "UPDATE companion_incidents SET strategies = '[\"a\"]', state = 'resolved'",
    )
    .await;
    assert_eq!(route(&db, &c, &inside, None).await, asks());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_companion_goal_pipeline_holds_only_its_goals_exact_profile() {
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    // `requestedProfile` as pipeline-manager binds it: the parsed form.
    let profile = json!({
        "executionScope": "run", "repoPath": "/repo", "repoPaths": [], "allowTimedOutCommands": false,
        "commands": [], "publicHosts": [], "packageManagers": [], "dockerProjects": [],
        "hostServices": false, "rememberDecisions": true, "overnight": false,
        "autoApproveGates": true, "allowCheckpointReplay": false,
    });
    let metadata = json!({
        "companionGoalId": G1,
        "permissionProfile": { "profile": profile, "repoPath": "/repo", "approvedBy": U1 },
    });
    sqlx::query(
        "INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status, metadata)
         VALUES ($1::uuid, 'root', $2::uuid, $3::uuid, $4::uuid, 't', 'development', 'running', $5::jsonb)",
    )
    .bind(P1)
    .bind(S1)
    .bind(U1)
    .bind(W1)
    .bind(metadata.to_string())
    .execute(&db)
    .await
    .unwrap();
    let mut stage = caller(S1);
    stage.metadata = obj(&json!({ "pipelineId": P1, "nodeKey": "build" }));
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_some()
    );
    // The goal's delegated profile changed: the bound one no longer holds.
    exec(&db, "UPDATE companion_goals SET execution_policy = jsonb_set(execution_policy, '{profile,overnight}', 'true')").await;
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_none()
    );
    exec(&db, "UPDATE companion_goals SET execution_policy = jsonb_set(execution_policy, '{profile,overnight}', 'false')").await;
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_some()
    );
    // Another goal id, or the goal paused.
    exec(
        &db,
        &format!(
            "UPDATE pipelines SET metadata = jsonb_set(metadata, '{{companionGoalId}}', '\"{U2}\"')"
        ),
    )
    .await;
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_none()
    );
    exec(
        &db,
        &format!(
            "UPDATE pipelines SET metadata = jsonb_set(metadata, '{{companionGoalId}}', '\"{G1}\"')"
        ),
    )
    .await;
    exec(&db, "UPDATE companion_goals SET state = 'paused'").await;
    assert!(
        run_grants::run_permission_profile(&db, &stage)
            .await
            .is_none()
    );
}

/// Through `dispatch`: an activation grant survives the pre-execution
/// recheck (`askStillAuthorized('companion-activation')`) and runs once;
/// with the revision moved, the same caller is refused before the handler.
#[tokio::test(flavor = "multi_thread")]
async fn activation_grant_runs_through_dispatch_and_rechecks() {
    use octipus_tools::middleware::{DispatchError, dispatch};
    use octipus_tools::permissions::{Permission, Rules};
    use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probe {
        handlers: Vec<Handler>,
        calls: AtomicUsize,
    }
    impl ToolGroup for Probe {
        fn id(&self) -> &'static str {
            "companion"
        }
        fn handlers(&self) -> &[Handler] {
            &self.handlers
        }
        fn permissions(&self) -> &[Permission] {
            &[Permission {
                action: "maintenance_review",
                description: "probe",
                default_level: Level::Ask,
                dangerous: true,
            }]
        }
        fn run(
            &self,
            _: &str,
            _: &Map<String, Value>,
            ctx: &ToolContext,
        ) -> Result<Value, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "source": ctx.authorization_source }))
        }
    }
    let (_pg, _url, db) = common::start_pg().await;
    seed(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let config = json!({ "enabled": true, "userId": U1, "roots": [root] });
    let runtime = maintenance_runtime(Some(&config), U1).unwrap();
    exec(
        &db,
        &format!(
            "INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy, revision)
               VALUES ('{U1}', '{W1}', true, 'repair', 4);
             UPDATE companion_goals SET execution_policy = NULL;
             UPDATE sessions SET kind = 'chat', context = jsonb_build_object('companionMaintenance',
               jsonb_build_object('binding', '{}', 'authorityRevision', 4)) WHERE id = '{S1}';",
            runtime.binding
        ),
    )
    .await;
    let probe = Arc::new(Probe {
        handlers: vec![Handler {
            name: "maintenance_review",
            description: "probe",
            permission_action: "maintenance_review",
            parameters: parameter_schema(&[]),
        }],
        calls: AtomicUsize::new(0),
    });
    let group: Arc<dyn ToolGroup> = probe.clone();
    let c = Caller {
        companion_maintenance: Some(config),
        ..caller(S1)
    };
    let ctx = ToolContext {
        user_id: U1.into(),
        session_id: S1.into(),
        ..ToolContext::default()
    };
    let rules = Rules::defaults();
    let args = Map::new();
    assert_eq!(
        dispatch(&db, &rules, &group, "maintenance_review", &args, &c, &ctx)
            .await
            .unwrap(),
        json!({ "source": "companion-activation" })
    );
    exec(&db, "UPDATE companion_settings SET revision = 5").await;
    assert!(matches!(
        dispatch(&db, &rules, &group, "maintenance_review", &args, &c, &ctx).await,
        Err(DispatchError::ApprovalBlocked(_))
    ));
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}
