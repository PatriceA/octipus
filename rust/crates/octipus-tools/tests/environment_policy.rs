//! The execution-environment middleware (C1bc-rest (c)) against Node:
//!
//! - `routeApprovalFor`'s environment step (src/security/approval-route.ts:
//!   162-176): automatic approval for an attended call, the background
//!   policy for an unattended one (`deny` refuses a write, never a read),
//!   a manifest DENY lifted only under account authority, a flow-guard ask
//!   passed only with network and data transfer allowed, `background: ask`
//!   making a session's call attended, and none of it for a remote turn;
//! - `BaseTool`'s host-integration refusal (src/tools/base-tool.ts:244-247);
//! - the grant's source and its `askStillAuthorized` recheck before the
//!   handler runs (src/security/approved-calls.ts:161-167).
//!
//! Needs Docker.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::unnecessary_wraps
)]

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octipus_tools::middleware::{
    ApprovalCall, Caller, DispatchError, EnvironmentLookup, EnvironmentPolicy, Route, dispatch,
    route_approval,
};
use octipus_tools::permissions::{Level, Permission, Rules, Scope};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const S1: &str = "55555555-5555-4555-8555-555555555555";

struct Probe {
    id: &'static str,
    handlers: Vec<Handler>,
    permissions: Vec<Permission>,
    calls: AtomicUsize,
}

impl ToolGroup for Probe {
    fn id(&self) -> &'static str {
        self.id
    }
    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }
    fn permissions(&self) -> &[Permission] {
        &self.permissions
    }
    fn run(&self, _: &str, _: &Map<String, Value>, _: &ToolContext) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "ok": true }))
    }
}

fn probe(id: &'static str, actions: &[(&'static str, Level)]) -> Arc<Probe> {
    Arc::new(Probe {
        id,
        handlers: actions
            .iter()
            .map(|(a, _)| Handler {
                name: a,
                description: "probe",
                permission_action: a,
                parameters: parameter_schema(&[]),
            })
            .collect(),
        permissions: actions
            .iter()
            .map(|(a, l)| Permission {
                action: a,
                description: "probe",
                default_level: *l,
                dangerous: false,
            })
            .collect(),
        calls: AtomicUsize::new(0),
    })
}

fn env(f: impl FnOnce(&mut EnvironmentPolicy)) -> Option<EnvironmentPolicy> {
    let mut e = EnvironmentPolicy {
        id: "e1".into(),
        revision: "3".into(),
        background: "ask".into(),
        ..EnvironmentPolicy::default()
    };
    f(&mut e);
    Some(e)
}

fn caller(attended: bool, session: &str, environment: Option<EnvironmentPolicy>) -> Caller {
    Caller {
        agent_id: "agent".into(),
        user_id: U1.into(),
        session_id: session.into(),
        attended: Some(attended),
        trigger: "user".into(),
        environment,
        ..Caller::default()
    }
}

async fn route(
    db: &PgPool,
    c: &Caller,
    action: &str,
    level: Level,
    source: Option<&str>,
) -> (Route, Level, Option<String>, Option<String>) {
    let call = ApprovalCall {
        tool_id: "probe".into(),
        action: action.into(),
        tool_name: Some(action.into()),
        args: Some(Map::new()),
        scoped_args: Map::new(),
        ..ApprovalCall::default()
    };
    let r = route_approval(db, c, &call, level, None, source.map(str::to_owned))
        .await
        .unwrap();
    (r.route, r.level, r.reason, r.source)
}

const ENV_SOURCE: &str = "execution-environment:e1:3";
const OWNER: &str = "Owner-approved environment policy";

#[tokio::test(flavor = "multi_thread")]
async fn route_approval_applies_the_environment_policy() {
    let (_pg, _url, db) = common::start_pg().await;
    let ask = Some("manifest");

    // Attended: `approval: automatic` approves; `ask` keeps asking.
    let auto = env(|e| e.approval_automatic = true);
    assert_eq!(
        route(
            &db,
            &caller(true, S1, auto.clone()),
            "write",
            Level::Ask,
            ask
        )
        .await,
        (
            Route::Execute,
            Level::Allow,
            Some(OWNER.into()),
            Some(ENV_SOURCE.into())
        )
    );
    let manual = env(|_| {});
    assert_eq!(
        route(
            &db,
            &caller(true, S1, manual.clone()),
            "write",
            Level::Ask,
            ask
        )
        .await
        .0,
        Route::AskHuman
    );

    // Unattended: the background policy decides, not `approval`.
    let bg_auto = env(|e| e.background = "automatic".into());
    assert_eq!(
        route(
            &db,
            &caller(false, "", bg_auto.clone()),
            "write",
            Level::Ask,
            ask
        )
        .await
        .3,
        Some(ENV_SOURCE.into())
    );
    assert_eq!(
        route(
            &db,
            &caller(false, "", auto.clone()),
            "write",
            Level::Ask,
            ask
        )
        .await
        .0,
        Route::Blocked,
        "approval: automatic does not approve background work"
    );
    let bg_deny = env(|e| {
        e.background = "deny".into();
        e.approval_automatic = true;
    });
    let denied = route(
        &db,
        &caller(false, S1, bg_deny.clone()),
        "write",
        Level::Ask,
        ask,
    )
    .await;
    assert_eq!(
        denied,
        (
            Route::Deny,
            Level::Deny,
            Some("This environment does not allow background changes. Open Settings → Environments & Access.".into()),
            Some("space-role".into())
        )
    );
    // A read is not a background change: it stays an ASK nobody can answer.
    assert_eq!(
        route(
            &db,
            &caller(false, S1, bg_deny.clone()),
            "read",
            Level::Ask,
            ask
        )
        .await
        .0,
        Route::Blocked
    );
    // Even an ALLOW write is refused in the background.
    assert_eq!(
        route(&db, &caller(false, S1, bg_deny), "write", Level::Allow, ask)
            .await
            .0,
        Route::Deny
    );

    // `background: ask`: a session's call becomes attended (it can wait for
    // a person); a call without a session stays blocked.
    assert_eq!(
        route(
            &db,
            &caller(false, S1, manual.clone()),
            "write",
            Level::Ask,
            ask
        )
        .await
        .0,
        Route::AskHuman
    );
    assert_eq!(
        route(&db, &caller(false, "", manual), "write", Level::Ask, ask)
            .await
            .0,
        Route::Blocked
    );

    // A DENY: lifted only from the manifest under account authority.
    let account = env(|e| {
        e.approval_automatic = true;
        e.account = true;
    });
    assert_eq!(
        route(
            &db,
            &caller(true, S1, account.clone()),
            "write",
            Level::Deny,
            ask
        )
        .await
        .3,
        Some(ENV_SOURCE.into())
    );
    assert_eq!(
        route(
            &db,
            &caller(true, S1, account),
            "write",
            Level::Deny,
            Some("rule")
        )
        .await
        .0,
        Route::Deny
    );
    assert_eq!(
        route(
            &db,
            &caller(true, S1, auto.clone()),
            "write",
            Level::Deny,
            ask
        )
        .await
        .0,
        Route::Deny
    );

    // A flow-guard ask: only with network and data transfer allowed.
    let flow = Some("flow-guard");
    assert_eq!(
        route(
            &db,
            &caller(true, S1, auto.clone()),
            "write",
            Level::Ask,
            flow
        )
        .await
        .0,
        Route::AskHuman
    );
    let open = env(|e| {
        e.approval_automatic = true;
        e.network = true;
        e.allow_data_transfer = true;
    });
    assert_eq!(
        route(&db, &caller(true, S1, open), "write", Level::Ask, flow)
            .await
            .3,
        Some(ENV_SOURCE.into())
    );

    // A remote turn never uses the environment.
    let mut remote = caller(false, S1, bg_auto);
    remote.trigger = "remote".into();
    let r = route(&db, &remote, "write", Level::Ask, ask).await;
    assert_eq!((r.0, r.3), (Route::Blocked, Some("manifest".into())));

    // No environment: unchanged.
    assert_eq!(
        route(&db, &caller(true, S1, None), "write", Level::Ask, ask)
            .await
            .0,
        Route::AskHuman
    );
}

async fn run(
    db: &PgPool,
    group: &Arc<Probe>,
    name: &str,
    c: &Caller,
) -> Result<Value, DispatchError> {
    let g: Arc<dyn ToolGroup> = group.clone();
    let ctx = ToolContext {
        user_id: U1.into(),
        session_id: c.session_id.clone(),
        ..ToolContext::default()
    };
    dispatch(db, &Rules::defaults(), &g, name, &Map::new(), c, &ctx).await
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatch_runs_environment_grants_and_refuses_host_integrations() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');"
    )))
    .execute(&db)
    .await
    .unwrap();

    // An ASK write approved by the background policy runs once, with the
    // grant as its authorization source; the recovery recheck
    // (`askStillAuthorized`) re-derives the same grant.
    let tool = probe("probe", &[("write", Level::Ask)]);
    let bg = env(|e| e.background = "automatic".into());
    assert_eq!(
        run(&db, &tool, "write", &caller(false, "", bg.clone()))
            .await
            .unwrap(),
        json!({ "ok": true })
    );
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    let source: String = sqlx::query_scalar(
        "SELECT details->>'authorizationSource' FROM audit_log WHERE action = 'permission_granted' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(source, ENV_SOURCE);

    // Without the environment the same call has nobody to ask.
    assert!(matches!(
        run(&db, &tool, "write", &caller(false, "", None)).await,
        Err(DispatchError::ApprovalBlocked(_))
    ));
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);

    // A host integration (`execution.kind: 'host'`) runs only in a host
    // environment with host services.
    let docker = probe("docker", &[("read", Level::Allow)]);
    let refusal = "This integration runs on the Octipus server and is not available in the selected environment. Use the registered shell in that environment for this operation, or configure host service access in Settings → Environments & Access.";
    for policy in [
        env(|e| e.ssh = true),
        env(|e| {
            e.ssh = true;
            e.host_services = true;
        }),
        env(|_| {}),
    ] {
        assert_eq!(
            run(&db, &docker, "read", &caller(false, "", policy)).await,
            Err(DispatchError::NotExecuted(refusal.into()))
        );
    }
    assert_eq!(docker.calls.load(Ordering::SeqCst), 0);
    for policy in [env(|e| e.host_services = true), None] {
        run(&db, &docker, "read", &caller(false, "", policy))
            .await
            .unwrap();
    }
    assert_eq!(docker.calls.load(Ordering::SeqCst), 2);
    // Any other tool runs in an SSH environment (it runs there itself).
    let other = probe("probe", &[("read", Level::Allow)]);
    run(
        &db,
        &other,
        "read",
        &caller(false, "", env(|e| e.ssh = true)),
    )
    .await
    .unwrap();
}

/// A live `executionEnvironmentFor` that answers `answer` at the recheck.
fn lookup(answer: Result<Option<EnvironmentPolicy>, String>) -> Option<EnvironmentLookup> {
    Some(EnvironmentLookup(Arc::new(move || {
        let answer = answer.clone();
        Box::pin(async move { answer })
    })))
}

/// `askStillAuthorized` re-resolves the environment just before the
/// handler (approved-calls.ts:161-167), and `PermissionManager.check`
/// turns a tool-default DENY into an ASK under account authority
/// (permissions.ts:250-252), at the decision and at the recheck.
#[tokio::test(flavor = "multi_thread")]
async fn dispatch_rechecks_the_live_environment_and_lifts_tool_default_denials() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let tool = probe("probe", &[("write", Level::Ask), ("delete", Level::Deny)]);
    let bg = env(|e| e.background = "automatic".into());
    let changed = "Permission changed before tool execution; obtain action authorization again.";

    // Edited (new revision), deleted, or refused between decision and
    // handler: the grant no longer holds and nothing runs.
    let edited = env(|e| {
        e.background = "automatic".into();
        e.revision = "4".into();
    });
    let edited_bg = edited.clone();
    for (now, expected) in [
        (Ok(edited), DispatchError::Failed(changed.into())),
        (Ok(None), DispatchError::Failed(changed.into())),
        (
            Err("Execution environment was removed".to_owned()),
            DispatchError::NotExecuted("Execution environment was removed".into()),
        ),
    ] {
        let c = Caller {
            environment_now: lookup(now),
            ..caller(false, "", bg.clone())
        };
        assert_eq!(run(&db, &tool, "write", &c).await, Err(expected));
    }
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    // An ALLOW call too: its handler context was built for the old
    // environment, so a changed one refuses it (read or write).
    let open = probe("open", &[("send", Level::Allow), ("read", Level::Allow)]);
    for action in ["send", "read"] {
        for now in [Ok(edited_bg.clone()), Ok(None)] {
            let c = Caller {
                environment_now: lookup(now),
                ..caller(false, "", bg.clone())
            };
            assert_eq!(
                run(&db, &open, action, &c).await,
                Err(DispatchError::Failed(changed.into())),
                "{action}"
            );
        }
        let c = Caller {
            environment_now: lookup(Ok(bg.clone())),
            ..caller(false, "", bg.clone())
        };
        run(&db, &open, action, &c).await.unwrap();
    }
    assert_eq!(open.calls.load(Ordering::SeqCst), 2);

    // Unchanged: it runs.
    let c = Caller {
        environment_now: lookup(Ok(bg.clone())),
        ..caller(false, "", bg.clone())
    };
    run(&db, &tool, "write", &c).await.unwrap();
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);

    // A tool-default DENY under account authority asks, so the
    // background policy approves it, and the recheck agrees.
    let account = env(|e| {
        e.background = "automatic".into();
        e.account = true;
    });
    let c = Caller {
        environment_now: lookup(Ok(account.clone())),
        ..caller(false, "", account.clone())
    };
    run(&db, &tool, "delete", &c).await.unwrap();
    assert_eq!(tool.calls.load(Ordering::SeqCst), 2);
    // Authority revoked before the handler: refused.
    let c = Caller {
        environment_now: lookup(Ok(bg.clone())),
        ..caller(false, "", account.clone())
    };
    assert!(matches!(
        run(&db, &tool, "delete", &c).await,
        Err(DispatchError::Failed(_))
    ));
    // Without account authority, or in a remote turn, the DENY stands.
    let denied = "Permission denied for probe.delete: Denied by the tool default; an explicit account authority grant is required";
    let remote = Caller {
        trigger: "remote".into(),
        ..caller(false, "", account.clone())
    };
    for c in [caller(false, "", bg.clone()), remote] {
        assert_eq!(
            run(&db, &tool, "delete", &c).await,
            Err(DispatchError::NotExecuted(denied.into()))
        );
    }
    assert_eq!(tool.calls.load(Ordering::SeqCst), 2);

    // The check itself (Node's reason and source).
    let deny = Permission {
        action: "delete",
        description: "probe",
        default_level: Level::Deny,
        dangerous: false,
    };
    for (authority, level, reason) in [
        (
            true,
            Level::Ask,
            "Account authority permits this action; apply the selected approval policy",
        ),
        (
            false,
            Level::Deny,
            "Denied by the tool default; an explicit account authority grant is required",
        ),
    ] {
        let scope = Scope {
            user_id: U1.into(),
            account_authority: authority,
            ..Scope::default()
        };
        let check = octipus_tools::permissions::check(
            &db,
            &Rules::defaults(),
            &scope,
            "probe",
            "delete",
            &Map::new(),
            Some(&deny),
            false,
        )
        .await
        .unwrap();
        assert_eq!(check.level, level);
        assert_eq!(check.source.as_deref(), Some("manifest"));
        assert_eq!(check.reason.as_deref(), Some(reason));
    }
}

#[test]
fn policy_reads_the_profile() {
    let p = EnvironmentPolicy::from_profile(&json!({
        "id": "e1", "revision": 7, "authority": "account", "approval": "automatic",
        "background": "deny", "network": true, "allowDataTransfer": true,
        "backend": "ssh", "hostServices": true,
    }));
    assert_eq!(p.source(), "execution-environment:e1:7");
    assert!(
        p.account
            && p.approval_automatic
            && p.network
            && p.allow_data_transfer
            && p.ssh
            && p.host_services
    );
    assert_eq!(p.background, "deny");
    let none = EnvironmentPolicy::from_profile(&json!({ "id": "e2" }));
    assert_eq!(none.source(), "execution-environment:e2:undefined");
    assert!(!none.account && !none.approval_automatic && !none.ssh);
}

/// Persisted JSON must not turn strings, numbers or containers into grants.
#[test]
fn policy_flags_require_exact_values() {
    for invalid in [
        Value::Null,
        json!(false),
        json!(1),
        json!("true"),
        json!([]),
        json!({}),
    ] {
        let p = EnvironmentPolicy::from_profile(&json!({
            "network": invalid, "allowDataTransfer": invalid, "hostServices": invalid,
            "authority": invalid, "approval": invalid, "backend": invalid,
        }));
        assert!(
            !p.network
                && !p.allow_data_transfer
                && !p.host_services
                && !p.account
                && !p.approval_automatic
                && !p.ssh,
            "malformed policy granted authority: {invalid}"
        );
    }
    for invalid in [Value::Null, json!([]), json!("automatic")] {
        let p = EnvironmentPolicy::from_profile(&invalid);
        assert!(!p.account && !p.approval_automatic && !p.network && !p.host_services);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn environment_grants_preserve_denials_and_require_both_flow_consents() {
    let (_pg, _url, db) = common::start_pg().await;
    for network in [false, true] {
        for transfer in [false, true] {
            let policy = env(|e| {
                e.account = true;
                e.approval_automatic = true;
                e.network = network;
                e.allow_data_transfer = transfer;
            });
            let c = caller(true, S1, policy);
            let flow = route(&db, &c, "write", Level::Ask, Some("flow-guard")).await;
            assert_eq!(
                flow.0,
                if network && transfer {
                    Route::Execute
                } else {
                    Route::AskHuman
                },
                "network={network}, allowDataTransfer={transfer}"
            );
            for source in ["rule", "stored", "flow-guard", "space-role"] {
                let denied = route(&db, &c, "write", Level::Deny, Some(source)).await;
                assert_eq!((denied.0, denied.1), (Route::Deny, Level::Deny), "{source}");
                assert_eq!(denied.3.as_deref(), Some(source));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_dev_host_access_does_not_override_explicit_denial() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, preferences) VALUES ($1::uuid, 'u1', '{}')")
        .bind(U1)
        .execute(&db)
        .await
        .unwrap();
    let tool = probe(
        "plugin-dev",
        &[("read", Level::Allow), ("write", Level::Deny)],
    );
    for ssh in [false, true] {
        for host_services in [false, true] {
            let policy = env(|e| {
                e.ssh = ssh;
                e.host_services = host_services;
                e.background = "automatic".into();
            });
            let c = caller(false, "", policy);
            let out = run(&db, &tool, "read", &c).await;
            assert_eq!(
                out.is_ok(),
                !ssh && host_services,
                "ssh={ssh}, hostServices={host_services}: {out:?}"
            );
            assert!(matches!(
                run(&db, &tool, "write", &c).await,
                Err(DispatchError::NotExecuted(_))
            ));
        }
    }
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
}

/// What an administrator approved as reading runs in a "Read only" environment;
/// what a person confirms each time is approved by no environment.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_read_is_a_read_and_an_environment_confirms_no_call_by_itself() {
    let (_pg, _url, db) = common::start_pg().await;
    let mcp = |approved_read, each_call| ApprovalCall {
        tool_id: "mcp".into(),
        action: "plugin-bank.get_balance".into(),
        tool_name: Some("plugin-bank.get_balance".into()),
        args: Some(Map::new()),
        approved_read,
        each_call,
        ..ApprovalCall::default()
    };
    let route = async |call: ApprovalCall, c: Caller, level| {
        let routed = route_approval(&db, &c, &call, level, None, None).await;
        routed.unwrap().route
    };
    let read_only = || caller(false, S1, env(|e| e.background = "deny".into()));
    assert_eq!(
        route(mcp(true, false), read_only(), Level::Allow).await,
        Route::Execute
    );
    assert_eq!(
        route(mcp(false, false), read_only(), Level::Allow).await,
        Route::Deny,
        "its name proves nothing"
    );
    let background = || caller(false, "", env(|e| e.background = "automatic".into()));
    let attended = || caller(true, S1, env(|e| e.approval_automatic = true));
    assert_eq!(
        route(mcp(false, false), background(), Level::Ask).await,
        Route::Execute
    );
    assert_eq!(
        route(mcp(false, true), background(), Level::Ask).await,
        Route::Blocked
    );
    assert_eq!(
        route(mcp(false, true), attended(), Level::Ask).await,
        Route::AskHuman
    );
}
