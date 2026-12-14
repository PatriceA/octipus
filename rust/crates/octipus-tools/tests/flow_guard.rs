//! The turn executor's flow guard through `dispatch` (C1bc-rest (b)),
//! against src/core/tool-executor.ts and src/security/flow-guard.ts: the
//! session's stored label read live, the call's own taint, the
//! group-channel audience, an e-mail run, the owner-only exemption, the
//! label a call that ran writes through (`observeFlow` →
//! `addFlowLabel`), the consent an approval prompt records, and a path
//! without the guard (`BaseTool` alone) that neither asks nor taints.
//!
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octipus_tools::flow_guard::Mode;
use octipus_tools::middleware::{Caller, DispatchError, dispatch};
use octipus_tools::permissions::{Level, Permission, Rules};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const S1: &str = "55555555-5555-4555-8555-555555555555";
const GROUP: &str = "66666666-6666-4666-8666-666666666666";

/// A group whose every action is ALLOW by default, so only the flow guard
/// can hold a call back.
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

fn probe(id: &'static str, actions: &[&'static str]) -> Arc<Probe> {
    Arc::new(Probe {
        id,
        handlers: actions
            .iter()
            .map(|a| Handler {
                name: a,
                description: "probe",
                permission_action: a,
                parameters: parameter_schema(&[]),
            })
            .collect(),
        permissions: actions
            .iter()
            .map(|a| Permission {
                action: a,
                description: "probe",
                default_level: Level::Allow,
                dangerous: false,
            })
            .collect(),
        calls: AtomicUsize::new(0),
    })
}

fn caller(session: &str, flow: Option<Mode>) -> Caller {
    Caller {
        agent_id: "agent".into(),
        user_id: U1.into(),
        session_id: session.into(),
        attended: Some(false),
        trigger: "user".into(),
        flow,
        ..Caller::default()
    }
}

async fn label(db: &PgPool, session: &str) -> Value {
    let l: Option<String> =
        sqlx::query_scalar("SELECT flow_label::text FROM sessions WHERE id = $1::uuid")
            .bind(session)
            .fetch_one(db)
            .await
            .unwrap();
    l.map_or(Value::Null, |l| serde_json::from_str(&l).unwrap())
}

async fn call(
    db: &PgPool,
    group: &Arc<Probe>,
    name: &str,
    args: Value,
    c: &Caller,
) -> Result<Value, DispatchError> {
    let g: Arc<dyn ToolGroup> = group.clone();
    let ctx = ToolContext {
        user_id: U1.into(),
        session_id: c.session_id.clone(),
        ..ToolContext::default()
    };
    dispatch(
        db,
        &Rules::defaults(),
        &g,
        name,
        args.as_object().unwrap(),
        c,
        &ctx,
    )
    .await
}

fn blocked(r: Result<Value, DispatchError>) -> String {
    match r {
        Err(DispatchError::ApprovalBlocked(m)) => m,
        other => panic!("expected a held-back call, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatch_applies_the_flow_guard_over_the_live_label() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES
           ('{S1}', '{U1}', 'webchat', 'a'), ('{GROUP}', '{U1}', 'slack', 'b');
         UPDATE sessions SET group_channel_id = gen_random_uuid() WHERE id = '{GROUP}';"
    )))
    .execute(&db)
    .await
    .unwrap();
    let data = probe("data", &["query"]);
    let web = probe("websearch", &["search"]);
    let msg = probe("messaging", &["send", "send_to_user"]);
    let on = caller(S1, Some(Mode::default()));

    // Private data, then outsider text: both run (a query carries no
    // secret) and the label is written through with the first sources.
    call(&db, &data, "query", json!({}), &on).await.unwrap();
    call(&db, &web, "search", json!({}), &on).await.unwrap();
    assert_eq!(
        label(&db, S1).await,
        json!({ "private": "data:query", "suspicious": "websearch:search" })
    );
    // A send now needs a human; this unattended run cannot ask.
    let held = blocked(call(&db, &msg, "send", json!({ "text": "x" }), &on).await);
    assert_eq!(
        held,
        "messaging.send: flow guard: this session mixed private data (data:query) with untrusted content (websearch:search); sending it out needs approval"
    );
    assert_eq!(msg.calls.load(Ordering::SeqCst), 0);
    // A message to the caller's own chats reaches no one else.
    call(
        &db,
        &msg,
        "send_to_user",
        json!({ "user_id": U1, "text": "x" }),
        &on,
    )
    .await
    .unwrap();
    // `agent.flowGuard: off` lets it through; the guard-less path too.
    let off = caller(
        S1,
        Some(Mode {
            off: true,
            email: false,
        }),
    );
    call(&db, &msg, "send", json!({}), &off).await.unwrap();
    call(&db, &msg, "send", json!({}), &caller(S1, None))
        .await
        .unwrap();
    assert_eq!(msg.calls.load(Ordering::SeqCst), 3);

    // A taint another process wrote is live at the next decision.
    sqlx::query(
        "UPDATE sessions SET flow_label = '{\"secret\": \"shell:execute\"}' WHERE id = $1::uuid",
    )
    .bind(S1)
    .execute(&db)
    .await
    .unwrap();
    let held = blocked(call(&db, &web, "search", json!({}), &on).await);
    assert!(
        held.contains("this session read credential material (shell:execute)"),
        "{held}"
    );
    // An e-mail run refuses any egress once it holds private data, even off.
    sqlx::query(
        "UPDATE sessions SET flow_label = '{\"private\": \"mail:read\"}' WHERE id = $1::uuid",
    )
    .bind(S1)
    .execute(&db)
    .await
    .unwrap();
    let email = caller(
        S1,
        Some(Mode {
            off: true,
            email: true,
        }),
    );
    let held = blocked(call(&db, &web, "search", json!({}), &email).await);
    assert!(
        held.contains("came in by email and read private data (mail:read)"),
        "{held}"
    );

    // The guard-less path neither asks nor taints.
    sqlx::query("UPDATE sessions SET flow_label = NULL WHERE id = $1::uuid")
        .bind(S1)
        .execute(&db)
        .await
        .unwrap();
    call(&db, &data, "query", json!({}), &caller(S1, None))
        .await
        .unwrap();
    assert_eq!(label(&db, S1).await, Value::Null);

    // A group thread: a private read asks, and the transcript taint is
    // stored like `markSharedAudience`'s.
    let group = caller(GROUP, Some(Mode::default()));
    let held = blocked(call(&db, &data, "query", json!({}), &group).await);
    assert!(
        held.contains(
            "this conversation is in a shared group channel and data:query reads private data"
        ),
        "{held}"
    );
    assert_eq!(
        label(&db, GROUP).await,
        json!({ "suspicious": "group-channel:transcript" })
    );
    db.close().await;
}

/// `requestApproval` records the session's label as the prompt's flow
/// consent (`flowConsentOf`), which a pipeline or run-wide grant later
/// requires to cover the label.
#[tokio::test(flavor = "multi_thread")]
async fn an_approval_prompt_records_the_live_label_as_consent() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, flow_label) VALUES
           ('{S1}', '{U1}', 'webchat', 'a', '{{\"secret\": \"filesystem:read_file\"}}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let id = octipus_tools::approval::request(
        &db,
        &caller(S1, Some(Mode::default())),
        "websearch",
        "search",
        &json!({}),
        "search",
    )
    .await
    .unwrap();
    let consent: String = sqlx::query_scalar(
        "SELECT (context->'flowConsent')::text FROM permission_requests WHERE id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&consent).unwrap(),
        json!({ "secret": true, "private": false, "suspicious": false })
    );
    db.close().await;
}
